mod batch_report;
pub mod canvas;
mod devtools;
pub mod events;
mod fill;
mod input_access;
mod journal;
mod lanes;
#[cfg(test)]
mod parallel_tests;
pub mod screen_request;
mod search;
mod tab;
mod targets;
pub mod terminal;
pub mod tools;
mod window;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ImageEncoder, RgbImage};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use self::input_access::{AppKey, AppTurns, BackgroundActions, InputAccess};
use self::targets::Condition;
use crate::a11y::element_map::{
    DEFAULT_MAX_TOKENS, ElementMap, IdRegistry, Line, SnapMode, UiElement, ViewOpts, is_text_role,
    is_visual_role, render_snapshot, role_abbrev,
};
use crate::a11y::events as a11y_events;
use crate::a11y::{
    A11yClient, ComboPopup, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ELEMENTS, PressViaAtspi, SnapshotResult,
    is_selectable_item_role,
};
use crate::activity::{self, ActivityTracker};
use crate::backends::{CompositorBackend, detect_backend};
use crate::input::MouseButton;
use crate::input::clipboard;
use crate::input::uinput::{
    UinputDriver, check_handover_ascii_with_bindings, check_handover_keys_with_bindings,
    is_direct_typeable, parse_key_with_shift,
};
use crate::profiles::{self, ProfileStore, RelativeActionHint};
use crate::session_lock::SessionLockGuard;
use crate::types::{Rect, WindowInfo};
use crate::vision::{labels, ocr, som};

const PROTOCOL_VERSION: &str = "2024-11-05";
pub const DESKTOP_PROTOCOL_VERSION: u32 = 1;
pub const MAX_CONCURRENT_SESSIONS: usize = 32;
const DEFAULT_MAX_WIDTH: u32 = 1280;
const DEFAULT_JPEG_QUALITY: u8 = 80;
const BOUNDS_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_JSON_RPC_LINE_BYTES: usize = 16 * 1024 * 1024;
const PARTIAL_LINE_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const SOCKET_CLIENT_TIMEOUT: Duration = Duration::from_secs(60);

fn current_uid() -> u32 {
    activity::current_uid()
}

/// Per-user private fallback directory used when `XDG_RUNTIME_DIR` is unset.
fn fallback_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/linux-desktop-mcp-{}", current_uid()))
}

/// Default UNIX socket path for daemon-backed CLI mode (`$XDG_RUNTIME_DIR/linux-desktop-mcp.sock`,
/// else `/tmp/linux-desktop-mcp-<uid>/linux-desktop-mcp.sock` inside a 0700 per-user directory).
pub fn default_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("linux-desktop-mcp.sock"),
        None => fallback_socket_dir().join("linux-desktop-mcp.sock"),
    }
}

/// Create `dir` with mode 0700 if missing. When `strict`, an existing directory must be a real
/// directory owned by us with mode 0700, otherwise it is refused (guards against `/tmp` squatting).
fn prepare_socket_dir(dir: &Path, strict: bool) -> Result<()> {
    activity::ensure_private_dir(dir, strict)
}

/// Remove a stale socket at `path`; refuses non-sockets and live listening daemons.
fn remove_stale_socket(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!(
                "{} exists and is not a socket; refusing to remove it",
                path.display()
            );
        }
        // Probe whether an active daemon is already listening before unlinking.
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!(
                "Another linux-desktop-mcp daemon is already listening on {}",
                path.display()
            );
        }
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// Removes the UNIX socket file on clean shutdown / drop.
struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Read a single newline-delimited UTF-8 line with a hard byte cap to prevent OOM DoS.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<String>> {
    read_bounded_line_with_partial_timeout(reader, buf, max_bytes, None).await
}

/// Like [`read_bounded_line`], waiting indefinitely while idle between messages, but enforcing
/// `partial_timeout` once the first byte of a line has arrived.
async fn read_bounded_line_with_partial_timeout<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    partial_timeout: Option<Duration>,
) -> Result<Option<String>> {
    buf.clear();
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        let available = match deadline {
            None => reader.fill_buf().await?,
            Some(dl) => tokio::time::timeout_at(dl, reader.fill_buf())
                .await
                .map_err(|_| {
                    anyhow!(
                        "Timed out waiting for complete JSON-RPC line within {}s",
                        partial_timeout.map_or(0, |d| d.as_secs())
                    )
                })??,
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len() + take > max_bytes {
                bail!("JSON-RPC line exceeds {max_bytes}-byte limit");
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len() + len > max_bytes {
            bail!("JSON-RPC line exceeds {max_bytes}-byte limit");
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        if deadline.is_none()
            && let Some(dur) = partial_timeout
        {
            deadline = Some(tokio::time::Instant::now() + dur);
        }
    }
    let s = String::from_utf8(std::mem::take(buf)).context("Invalid UTF-8 in JSON-RPC line")?;
    Ok(Some(s))
}

/// Mapping from the most recent screenshot's pixel space to logical screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShotTransform {
    /// Logical screen origin of the captured region.
    pub origin_x: i32,
    pub origin_y: i32,
    /// Logical pixels per returned-image pixel.
    pub logical_per_px_x: f64,
    pub logical_per_px_y: f64,
    /// Dimensions of the returned (possibly downscaled) image.
    pub img_w: u32,
    pub img_h: u32,
}

impl ShotTransform {
    /// Map an image pixel `(x, y)` to absolute logical screen coordinates.
    pub fn to_screen(&self, x: i64, y: i64) -> (i32, i32) {
        (
            (self.origin_x as f64 + x as f64 * self.logical_per_px_x).round() as i32,
            (self.origin_y as f64 + y as f64 * self.logical_per_px_y).round() as i32,
        )
    }

    /// Map an image pixel `(x, y)` to absolute logical screen coordinates after bounds-checking
    /// that `(x, y)` lies within `[0, img_w] x [0, img_h]`.
    pub fn to_screen_checked(&self, x: i64, y: i64) -> Result<(i32, i32)> {
        if x < 0 || y < 0 || x > i64::from(self.img_w) || y > i64::from(self.img_h) {
            bail!(
                "Screenshot coordinate ({x}, {y}) is outside last screenshot bounds ({}x{}); \
                 pass coord_space=\"screen\" for full-screen coordinates",
                self.img_w,
                self.img_h
            );
        }
        Ok(self.to_screen(x, y))
    }

    /// Scale factors (image px per logical px) used to draw logical rects onto the image.
    pub fn image_px_per_logical(&self) -> (f64, f64) {
        (1.0 / self.logical_per_px_x, 1.0 / self.logical_per_px_y)
    }
}

/// Output size after optional downscale to `max_width` (0 = native); keeps aspect ratio.
fn resized_dims(orig_w: u32, orig_h: u32, max_width: u32) -> (u32, u32) {
    if max_width > 0 && orig_w > max_width {
        let new_h = ((orig_h as f64) * (max_width as f64 / orig_w as f64))
            .round()
            .max(1.0) as u32;
        (max_width, new_h)
    } else {
        (orig_w, orig_h)
    }
}

/// Build the screenshot transform from the logical capture region and the final image size.
///
/// `grim` captures physical pixels while window rects / AT-SPI2 extents are logical, so the
/// logical size of the region (not the captured pixel size) defines the scale. Equivalent to
/// `image_px_per_logical (orig/logical) * resize_factor (out/orig)`.
fn shot_transform(logical: Rect, out_w: u32, out_h: u32) -> ShotTransform {
    ShotTransform {
        origin_x: logical.x,
        origin_y: logical.y,
        logical_per_px_x: logical.width.max(1) as f64 / out_w.max(1) as f64,
        logical_per_px_y: logical.height.max(1) as f64 / out_h.max(1) as f64,
        img_w: out_w,
        img_h: out_h,
    }
}

const MAX_BATCH_ACTIONS: usize = 100;
/// A batch holds the input lock throughout: steps past the 20th start only within this time, so
/// other input does not wait long (and the reply beats a client's 60 s timeout).
const LONG_BATCH_MAX: Duration = Duration::from_secs(50);
const SHORT_BATCH_STEPS: usize = 20;
const DEFAULT_SETTLE_MS: u64 = 150;
const EXPECT_DEFAULT_TIMEOUT_MS: u64 = 1500;

/// Tools that change desktop state and therefore observe afterwards.
fn is_mutating_tool(name: &str) -> bool {
    activity::is_mutating_tool(name)
}

fn is_mutating_call(name: &str, args: &Value) -> bool {
    activity::is_mutating_call(name, args)
}

/// Wait after a `pointer:false` action before the next input: apps apply AT-SPI actions
/// asynchronously, and back-to-back actions were dropped live (gnome-calculator: 60 ms apart lost
/// presses, 600 ms apart never did) even though each `DoAction` reported success.
const DEFAULT_BACKGROUND_SETTLE_MS: u64 = 400;

/// After a background action on `target_id`: the window the user had focused, when focus has
/// since moved to the target's process or workspace (the app took the user's screen).
fn focus_to_restore<'a>(
    target_id: &str,
    before: &'a [WindowInfo],
    after: &[WindowInfo],
) -> Option<&'a WindowInfo> {
    let target = after
        .iter()
        .find(|w| w.id == target_id)
        .or_else(|| before.iter().find(|w| w.id == target_id))?;
    let prev = before.iter().find(|w| w.focused)?;
    let now = after.iter().find(|w| w.focused)?;
    let prev_is_target = prev.id == target.id
        || (prev.pid.is_some() && prev.pid == target.pid)
        || prev.workspace == target.workspace;
    let now_is_target = now.id == target.id
        || (now.pid.is_some() && now.pid == target.pid)
        || now.workspace == target.workspace;
    (now.id != prev.id && now_is_target && !prev_is_target && after.iter().any(|w| w.id == prev.id))
        .then_some(prev)
}

/// New windows (not in `before`) of the same process as `target_id` that are on a different
/// workspace than it: popups/dialogs a background action opened on the user's workspace.
fn windows_to_rehome<'a>(
    target_id: &str,
    before: &[WindowInfo],
    after: &'a [WindowInfo],
) -> Vec<&'a WindowInfo> {
    let Some(target) = after.iter().find(|w| w.id == target_id) else {
        return Vec::new();
    };
    let Some(pid) = target.pid else {
        return Vec::new();
    };
    after
        .iter()
        .filter(|w| {
            w.id != target.id
                && w.pid == Some(pid)
                && w.workspace != target.workspace
                && !before.iter().any(|b| b.id == w.id)
        })
        .collect()
}

/// Firefox and other Gecko apps (by window class).
fn is_gecko_class(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    [
        "firefox",
        "librewolf",
        "thunderbird",
        "floorp",
        "waterfox",
        "zen",
    ]
    .iter()
    .any(|g| c.contains(g))
}

/// Why a Gecko window has no tree at all: Firefox starts its accessibility support only once one
/// of its windows has had focus, unless launched with `GNOME_ACCESSIBILITY=1` (measured: 2 of 5
/// launches that never had focus stayed unregistered for 25-40 s; 3 of 3 with the variable
/// registered within ~3 s).
pub(super) const GECKO_NO_TREE: &str = "Firefox starts its accessibility support only after one of its windows has had focus: desktop_focus it once and snapshot again, or launch Firefox with GNOME_ACCESSIBILITY=1 set (e.g. `env = GNOME_ACCESSIBILITY,1` in the compositor config)";

/// Explain an (almost) empty accessibility tree, which otherwise leaves an agent stuck.
fn sparse_tree_hint(
    elements: usize,
    visited: usize,
    matched_app: bool,
    has_screenshot: bool,
    class: Option<&str>,
) -> Option<String> {
    if elements > 2 || visited >= 50 {
        return None;
    }
    if !matched_app && class.is_some_and(is_gecko_class) {
        return Some(format!(
            "hint: no accessibility tree matched this window. {GECKO_NO_TREE}"
        ));
    }
    let what = if matched_app {
        "this window exposes almost no accessibility tree"
    } else {
        "no accessibility tree matched this window"
    };
    let pixels = if has_screenshot {
        "use the screenshot with desktop_zoom/desktop_ocr and coord_space:\"screenshot\""
    } else {
        "use include_screenshot:true with desktop_zoom/desktop_ocr (the window must be on a visible workspace)"
    };
    Some(format!(
        "hint: {what}. Electron/Chromium apps (VS Code, Slack, chat apps): relaunch them with \
         --force-renderer-accessibility. Apps without AT-SPI support (Zed, games, canvases): {pixels}"
    ))
}

/// Wheel notches per `desktop_scroll` call: more skips content between observations.
const MAX_SCROLL_NOTCHES: i64 = 10;
/// Pause before re-walking to measure a scroll (smooth scrolling animates for ~100-200 ms).
const SCROLL_MEASURE_DELAY_MS: u64 = 250;

/// Median vertical pixel shift of elements that moved between `before` and `after`.
fn median_scroll_shift_px(before: &HashMap<String, i32>, after: &[(String, i32)]) -> Option<i32> {
    let mut shifts: Vec<i32> = after
        .iter()
        .filter_map(|(k, y)| before.get(k).map(|b| y - b))
        .filter(|d| *d != 0)
        .collect();
    if shifts.is_empty() {
        return None;
    }
    shifts.sort_unstable();
    Some(shifts[shifts.len() / 2])
}

/// How far the content moved, from element `y`s keyed by identity before and after a scroll:
/// the median shift of the elements that moved (fixed headers and toolbars stay put).
fn describe_scroll_shift(before: &HashMap<String, i32>, after: &[(String, i32)]) -> String {
    let mut shifts: Vec<i32> = after
        .iter()
        .filter_map(|(k, y)| before.get(k).map(|b| y - b))
        .filter(|d| *d != 0)
        .collect();
    if shifts.is_empty() {
        let common = after.iter().filter(|(k, _)| before.contains_key(k)).count();
        let appeared = after.len() - common;
        let gone = before.len().saturating_sub(common);
        return if common == 0 {
            "content changed completely (no element in common), so the distance is unknown"
                .to_string()
        } else if appeared > 0 && gone > 0 {
            // Only fixed parts (headers, sidebars) stayed: everything that scrolls left the view.
            format!(
                "content moved more than the visible area ({gone} elements left the view, {appeared} new), so the distance is unknown: scroll fewer notches to keep your place"
            )
        } else {
            "content did not move (end of the scrollable area, or the wheel went to another part of the window)".to_string()
        };
    }
    shifts.sort_unstable();
    let median = shifts[shifts.len() / 2];
    format!(
        "content moved ~{} px {} (measured from {} elements)",
        median.abs(),
        if median < 0 {
            "up, i.e. the view scrolled down"
        } else {
            "down, i.e. the view scrolled up"
        },
        shifts.len()
    )
}

fn background_settle_ms(args: &Value) -> u64 {
    args.get("action_settle_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_BACKGROUND_SETTLE_MS)
        .min(5000)
}

fn settle_ms(args: &Value) -> u64 {
    args.get("settle_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SETTLE_MS)
        .min(5000)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettleMode {
    Fixed,
    Auto,
}

fn parse_settle_mode(args: &Value) -> Result<SettleMode> {
    match args.get("settle") {
        None | Some(Value::Null) => Ok(SettleMode::Fixed),
        Some(Value::String(s)) if s == "fixed" => Ok(SettleMode::Fixed),
        Some(Value::String(s)) if s == "auto" => Ok(SettleMode::Auto),
        Some(other) => bail!("Invalid `settle` mode {other}: expected \"fixed\" or \"auto\""),
    }
}

fn auto_settle_cap_ms(args: &Value) -> u64 {
    args.get("settle_ms")
        .and_then(Value::as_u64)
        .unwrap_or(a11y_events::AUTO_DEFAULT_MAX_WAIT.as_millis() as u64)
        .min(5000)
}

/// Human label for the activity target: the class of the window `spec` names (id, `class:`
/// selector, or class/title substring), else of the focused window; falls back to `spec` itself.
fn target_label(windows: &[WindowInfo], spec: Option<&str>) -> String {
    let Some(spec) = spec else {
        return windows
            .iter()
            .find(|w| w.focused)
            .map(|w| w.class.clone())
            .unwrap_or_default();
    };
    let lower = spec.to_ascii_lowercase();
    let found = windows_for_selector(windows, spec)
        .into_iter()
        .next()
        .or_else(|| {
            windows.iter().find(|w| {
                w.id == spec
                    || w.class.to_ascii_lowercase().contains(&lower)
                    || w.title.to_ascii_lowercase().contains(&lower)
            })
        });
    found.map_or_else(|| spec.to_string(), |w| w.class.clone())
}

fn allowed_list(allowed: &[String]) -> String {
    allowed.join(",")
}

/// Why input is refused: the focused window is missing or not on an allowed workspace.
fn input_block_reason(allowed: &[String], windows: &[WindowInfo]) -> Option<String> {
    if allowed.is_empty() {
        return None;
    }
    match windows.iter().find(|w| w.focused) {
        None => Some(format!(
            "Input blocked: no focused window (allowed: {})",
            allowed_list(allowed)
        )),
        Some(w) if allowed.contains(&w.workspace) => None,
        Some(w) => Some(format!(
            "Input blocked: focused window {} is on workspace {} (allowed: {})",
            w.class,
            w.workspace,
            allowed_list(allowed)
        )),
    }
}

/// Windows a `desktop_focus` selector refers to: a bare address, or `address:`/`class:`/
/// `title:`/`pid:` selectors (class/title match case-insensitively as substrings).
fn windows_for_selector<'a>(windows: &'a [WindowInfo], spec: &str) -> Vec<&'a WindowInfo> {
    let spec = spec.trim();
    let (kind, val) = spec.split_once(':').unwrap_or(("address", spec));
    let val_l = val.to_ascii_lowercase();
    windows
        .iter()
        .filter(|w| match kind {
            "address" => w.id == val,
            "class" => w.class.to_ascii_lowercase().contains(&val_l),
            "title" => w.title.to_ascii_lowercase().contains(&val_l),
            "pid" => w.pid.is_some_and(|p| p.to_string() == val),
            _ => false,
        })
        .collect()
}

/// Why `desktop_focus` is refused: no window matches, or one matched window is off-limits.
fn focus_block_reason(allowed: &[String], windows: &[WindowInfo], spec: &str) -> Option<String> {
    if allowed.is_empty() {
        return None;
    }
    // The same selectors desktop_snapshot takes: an ID, or a class/title substring.
    let matched = windows_matching(windows, spec);
    if matched.is_empty() {
        return Some(format!(
            "Input blocked: Focus blocked: no window matches `{spec}` (allowed: {})",
            allowed_list(allowed)
        ));
    }
    matched
        .iter()
        .find(|w| !allowed.contains(&w.workspace))
        .map(|w| {
            format!(
                "Input blocked: Focus blocked: window {} is on workspace {} (allowed: {})",
                w.class,
                w.workspace,
                allowed_list(allowed)
            )
        })
}

/// `pointer:false` on a tool that supports background (AT-SPI) input.
/// For `desktop_focus`, only element-targeted calls (`element_id`/`target`) are background input;
/// window-level `desktop_focus(window_id)` always switches compositor focus and must pass the
/// window workspace guard even if `pointer:false` is passed.
fn is_background_call(tool: &str, args: &Value) -> bool {
    // Filling is AT-SPI only; a window's place, a page's DevTools and a terminal's own channel take
    // no focus and no pointer.
    if matches!(
        tool,
        "desktop_fill" | "desktop_window" | "desktop_tab" | "desktop_terminal"
    ) {
        return true;
    }
    let element = args.get("element_id").is_some_and(|v| !v.is_null())
        || args.get("target").is_some_and(|v| !v.is_null());
    match args.get("pointer").and_then(Value::as_bool) {
        Some(true) => false,
        // Strict background: press/type without an element are refused later with a clear error.
        Some(false) => match tool {
            "desktop_press" | "desktop_type" => true,
            "desktop_focus" => element,
            _ => false,
        },
        // Auto starts in the background when it has an element to act on.
        None => element && matches!(tool, "desktop_press" | "desktop_type" | "desktop_focus"),
    }
}

/// `argv` of `desktop_launch`: a list of strings, never a shell line.
fn parse_argv(args: &Value) -> Result<Vec<String>> {
    const HINT: &str = "`argv` must be a list of strings, program first (no shell), e.g. [\"gedit\", \"/home/me/a.txt\"]";
    let list = args
        .get("argv")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!(HINT))?;
    let argv: Option<Vec<String>> = list
        .iter()
        .map(|v| v.as_str().filter(|s| !s.contains('\0')).map(str::to_string))
        .collect();
    match argv {
        Some(a) if a.first().is_some_and(|p| !p.trim().is_empty()) => Ok(a),
        _ => bail!(HINT),
    }
}

/// Pointer distance (px) beyond which the user is considered to have moved the pointer.
const USER_MOVED_THRESHOLD_PX: i64 = 4;

/// Build the `desktop_cursor` result. `user_moved` is `false` until the agent has placed the
/// pointer, and `true` when the current position is more than a few pixels from the last
/// agent-placed one. All coordinates are `null` when the backend has no cursor query.
fn cursor_report(current: Option<(i32, i32)>, last_agent: Option<(i32, i32)>) -> Value {
    let Some((x, y)) = current else {
        return json!({
            "supported": false,
            "x": null, "y": null,
            "last_agent_x": null, "last_agent_y": null,
            "user_moved": false
        });
    };
    let user_moved = last_agent.is_some_and(|(lx, ly)| {
        let (dx, dy) = ((x - lx) as i64, (y - ly) as i64);
        dx * dx + dy * dy > USER_MOVED_THRESHOLD_PX * USER_MOVED_THRESHOLD_PX
    });
    json!({
        "supported": true,
        "x": x, "y": y,
        "last_agent_x": last_agent.map(|p| p.0),
        "last_agent_y": last_agent.map(|p| p.1),
        "user_moved": user_moved
    })
}

/// Optional `pointer` argument (default `true`).
/// How an element-targeted press/type/focus delivers input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    /// `pointer` omitted: AT-SPI in the background first; if the app refuses, focus the window
    /// (only on a visible workspace), verify it, then real input.
    Auto,
    /// `pointer: true`: real mouse/keys (AT-SPI actions still preferred for presses).
    Real,
    /// `pointer: false`: AT-SPI only, never real input.
    Background,
}

fn parse_pointer(args: &Value) -> Result<InputMode> {
    match args.get("pointer") {
        None | Some(Value::Null) => Ok(InputMode::Auto),
        Some(Value::Bool(true)) => Ok(InputMode::Real),
        Some(Value::Bool(false)) => Ok(InputMode::Background),
        Some(_) => bail!("`pointer` must be a boolean"),
    }
}

/// An off-screen page element has no on-screen point to click.
/// `(label: "a"; "b")`, or nothing without texts.
fn new_texts_note<'a>(label: &str, texts: impl Iterator<Item = &'a String>) -> String {
    const MAX: usize = 6;
    let all: Vec<&String> = texts.collect();
    if all.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = all
        .iter()
        .take(MAX)
        .map(|t| format!("{:?}", t.chars().take(200).collect::<String>()))
        .collect();
    let more = match all.len().saturating_sub(MAX) {
        0 => String::new(),
        n => format!("; and {n} more"),
    };
    format!("({label}: {}{more})\n", shown.join("; "))
}

fn offscreen_no_click(name: &str) -> String {
    format!(
        "`{name}` is outside the visible part of the page, so it has no point to click, and its accessibility action did not work. No input was sent. Scroll it into view (desktop_scroll on the page, on a visible workspace), snapshot, and retry"
    )
}

/// Reply suffix for auto mode falling back to real input.
fn auto_note(why: &str, focused: &str) -> String {
    let focused = if focused.is_empty() {
        String::new()
    } else {
        format!("; {focused}")
    };
    format!(" (auto: background input refused: {why}{focused})")
}

/// Element IDs (`e12`) mentioned in tool output text.
fn element_ids_in(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() {
            let start = i;
            i += 1;
            if bytes[start] != b'e'
                || (start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_'))
            {
                continue;
            }
            let mut end = start + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end == start + 1
                || (end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'_'))
            {
                continue;
            }
            i = end;
            return Some(&text[start..end]);
        }
        None
    })
}

/// Why background input on an element is refused by `--allow-workspace`: the window that owns
/// the element (`window_key`, the snapshot's window) must be on an allowed workspace. The focused
/// window is irrelevant. Without a window-scoped snapshot the call is refused (fail closed).
fn target_window_block_reason(
    allowed: &[String],
    windows: &[WindowInfo],
    window_key: Option<&str>,
) -> Option<String> {
    if allowed.is_empty() {
        return None;
    }
    match window_key.filter(|k| *k != "all") {
        Some(key) => match windows.iter().find(|w| w.id == key) {
            Some(w) if allowed.contains(&w.workspace) => None,
            Some(w) => Some(format!(
                "Input blocked: target window {} is on workspace {} (allowed: {})",
                w.class,
                w.workspace,
                allowed_list(allowed)
            )),
            None => Some(format!(
                "Input blocked: target window {key} not found (allowed: {})",
                allowed_list(allowed)
            )),
        },
        // The owning window is unknown (an "all" snapshot). Element positions can't identify it:
        // windows on different workspaces share screen coordinates, and on Wayland AT-SPI
        // positions are window-relative. Fail closed instead of guessing.
        None => Some(format!(
            "Input blocked: the window owning this element is unknown; take a snapshot of one window (window: \"<id>\") before element-targeted input (allowed: {})",
            allowed_list(allowed)
        )),
    }
}
/// Warning line `desktop_type` appends when no focused element can take text.
const NO_EDITABLE_FOCUS: &str =
    "warning: no editable element has focus; text may have gone nowhere";

const DEFAULT_STEP_DELAY_MS: u64 = 60;

/// Pause between `desktop_batch` actions so slow toolkits (Swing) can process each one.
/// Window a `window_id` argument selects: `all` = none, a selector/id/class/title substring, or
/// (absent) the focused window.
/// Why pixels captured at `win`'s rect would not show `win` (its workspace isn't on screen), or
/// `None` when it is visible or visibility is unknown.
fn offscreen_reason(win: &WindowInfo, visible: Option<&[String]>) -> Option<String> {
    let visible = visible?;
    if visible.iter().any(|ws| ws == &win.workspace) {
        return None;
    }
    Some(format!(
        "window {} is on workspace {}, which isn't visible (visible: {}); desktop_focus it first",
        win.class,
        win.workspace,
        if visible.is_empty() {
            "none".to_string()
        } else {
            visible.join(", ")
        }
    ))
}

/// Roles a pointer press clicks instead of running their AT-SPI action.
fn is_text_field_role(role: &str) -> bool {
    matches!(
        role,
        "entry" | "text" | "password text" | "combo box" | "terminal"
    )
}

/// Windows matching a selector: exact selector matches first, else ID / class / title substring
/// (case-insensitive), as `desktop_snapshot` accepts.
fn windows_matching<'a>(windows: &'a [WindowInfo], spec: &str) -> Vec<&'a WindowInfo> {
    let exact = windows_for_selector(windows, spec);
    if !exact.is_empty() {
        return exact;
    }
    let lower = spec.to_ascii_lowercase();
    windows
        .iter()
        .filter(|w| {
            w.id == spec
                || w.class.to_ascii_lowercase().contains(&lower)
                || w.title.to_ascii_lowercase().contains(&lower)
        })
        .collect()
}

/// A screenshot is taken no sooner than this after real input. Compositors animate closing dialogs
/// and menus for 200-300 ms: an earlier picture shows a dialog that is already gone, and the agent
/// clicks it again, on whatever is underneath.
const SCREENSHOT_SETTLE: Duration = Duration::from_millis(500);

/// Remind a busy agent to update the on-screen status when it is older than this.
const STATUS_REMIND_AFTER: Duration = Duration::from_secs(120);

/// After this long without real input, the next one starts a new task for [`UserPlace`].
const USER_PLACE_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// Where the user was before the agent took over the pointer or keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UserPlace {
    window: String,
    workspace: String,
}

/// A window the agent's real input went to, kept after it closes (see `agent_in_front`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentWindow {
    id: String,
    pid: Option<i32>,
    workspace: String,
}

const VIRTUAL_SCREEN_INSTRUCTIONS: &str = "You have a virtual screen of your own, separate from the user's desktop: start programs with desktop_launch and use mouse and keyboard freely, nobody is interrupted. You cannot see or use windows on the user's desktop, and everything you start here closes when this session ends, so save files. The user sees a status line: say what you are doing with desktop_status when the step changes, and call it with done:true when the task is finished or you stop.";

/// Tools that only make sense on the user's own desktop.
fn virtual_screen_refusal(name: &str, args: &Value, confirm: bool) -> Option<String> {
    match name {
        "desktop_request_screen"
            if !confirm || args.get("mode").and_then(Value::as_str) == Some("handover") =>
        {
            Some("Not needed: this is your own virtual screen, so real input is always allowed. Send it directly".into())
        }
        "overlay_text" | "overlay_image" | "overlay_draw" => Some(format!(
            "`{name}` draws on the user's screen, but your windows are on a virtual screen they are not looking at. Use overlay_bubble (anchor \"corner\") to tell them something"
        )),
        "overlay_bubble"
            if args
                .get("anchor")
                .is_some_and(|a| !a.is_null() && a.as_str() != Some("corner")) =>
        {
            Some("Only anchor \"corner\" works from a virtual screen: positions there mean nothing on the user's screen".into())
        }
        _ => None,
    }
}

/// Explains labels read from the picture, at the top of a snapshot.
fn labels_hint(n: usize, no_text: Option<&str>, matched_app: bool, image: bool) -> String {
    let mut s = format!(
        "(this window has no usable accessibility tree: {n} labels were read from the picture instead (ocr = text, ico = an icon or shape without text). Press them by ID or name like any element; this uses real input."
    );
    if image {
        s.push_str(" For anything unlabelled use x/y with coord_space:\"screenshot\".");
    }
    if let Some(why) = no_text {
        let _ = write!(s, " Text could not be read: {why}");
    }
    if !matched_app {
        s.push_str(" Electron/Chromium apps show a real tree when started with --force-renderer-accessibility.");
    }
    s.push_str(")\n");
    s
}

/// Plain words for the on-screen status. Never includes typed text or element names: the line is
/// shown on a screen other people may see.
fn status_words(name: &str, args: &Value) -> Option<String> {
    Some(match name {
        "desktop_press" | "desktop_double_click" | "desktop_long_press" => "Clicking".into(),
        "desktop_type" => "Typing".into(),
        "desktop_fill" => "Filling in a form".into(),
        "desktop_hotkey" => {
            let keys: Vec<&str> = args
                .get("keys")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            // A single plain character is typed text, not a shortcut.
            if keys.len() < 2 && keys.iter().all(|k| k.chars().count() < 2) {
                "Pressing a key".into()
            } else {
                format!("Pressing {}", keys.join("+"))
            }
        }
        "desktop_scroll" => "Scrolling".into(),
        "desktop_drag" => "Dragging".into(),
        "desktop_focus" => "Switching window".into(),
        "desktop_window" => "Arranging windows".into(),
        "desktop_tab" if is_mutating_call(name, args) => "Working in a web page".into(),
        "desktop_tab" => "Looking at the screen".into(),
        "desktop_terminal" => "Using a terminal".into(),
        "desktop_batch" => "Doing several steps".into(),
        "desktop_launch" => "Opening an app".into(),
        "desktop_wait_for" => "Waiting for the app".into(),
        "desktop_snapshot" | "desktop_zoom" | "desktop_ocr" | "desktop_get_text" => {
            "Looking at the screen".into()
        }
        _ => return None,
    })
}

/// Record each open window's current title in `past` (bounded), and forget closed windows.
fn remember_titles(past: &mut HashMap<String, Vec<String>>, windows: &[WindowInfo]) {
    past.retain(|id, _| windows.iter().any(|w| &w.id == id));
    for w in windows {
        let titles = past.entry(w.id.clone()).or_default();
        if !w.title.is_empty() && titles.last() != Some(&w.title) {
            titles.retain(|t| t != &w.title);
            titles.push(w.title.clone());
            if titles.len() > 8 {
                titles.remove(0);
            }
        }
    }
}

/// When `window`/`window_id` (top level or in batch steps) matches no open window but matches an
/// earlier title of exactly one, rewrite it to that window's ID. Returns the new args and a note.
fn resolve_past_titles(
    past: &HashMap<String, Vec<String>>,
    windows: &[WindowInfo],
    args: &Value,
) -> Option<(Value, String)> {
    let resolve = |spec: &str| -> Option<&WindowInfo> {
        if spec == "all" || !windows_matching(windows, spec).is_empty() {
            return None;
        }
        let lower = spec.to_lowercase();
        let hits: Vec<&WindowInfo> = windows
            .iter()
            .filter(|w| {
                past.get(&w.id).is_some_and(|ts| {
                    ts.iter()
                        .any(|t| t != &w.title && t.to_lowercase().contains(&lower))
                })
            })
            .collect();
        (hits.len() == 1).then(|| hits[0])
    };
    let mut out = args.clone();
    let mut notes: Vec<String> = Vec::new();
    let mut fix = |obj: &mut Value| {
        let mut fix_one = |slot: &mut Value, by_title: bool| {
            if let Some(spec) = slot.as_str().map(str::to_string)
                && let Some(w) = resolve(&spec)
            {
                let note = format!(
                    "(window `{spec}` is now titled {:?}: used it, {})",
                    w.title, w.id
                );
                if !notes.contains(&note) {
                    notes.push(note);
                }
                *slot = Value::String(if by_title {
                    w.title.clone()
                } else {
                    w.id.clone()
                });
            }
        };
        for key in ["window", "window_id"] {
            match obj.get_mut(key) {
                Some(v) if v.is_string() => fix_one(v, false),
                // wait_for's `window: {title}` condition.
                Some(v) if v.is_object() => {
                    if let Some(t) = v.get_mut("title") {
                        fix_one(t, true);
                    }
                }
                _ => {}
            }
        }
        if let Some(t) = obj.get_mut("target").and_then(|t| t.get_mut("window")) {
            fix_one(t, false);
        }
    };
    fix(&mut out);
    let fix_steps = |holder: &mut Value, fix: &mut dyn FnMut(&mut Value)| {
        for step in holder
            .get_mut("actions")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            match step.get_mut("args") {
                Some(a) if a.is_object() => fix(a),
                _ => fix(step),
            }
        }
    };
    fix_steps(&mut out, &mut fix);
    for lane in out
        .get_mut("lanes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        fix(lane);
        fix_steps(lane, &mut fix);
    }
    (!notes.is_empty()).then(|| (out, notes.join(" ")))
}

fn pick_window(windows: &[WindowInfo], window_arg: Option<&str>) -> Result<Option<WindowInfo>> {
    Ok(match window_arg {
        Some("all") => None,
        Some(spec) => {
            let lower = spec.to_ascii_lowercase();
            let found = windows_for_selector(windows, spec)
                .into_iter()
                .next()
                .or_else(|| {
                    windows.iter().find(|w| {
                        w.id == spec
                            || w.class.to_ascii_lowercase().contains(&lower)
                            || w.title.to_ascii_lowercase().contains(&lower)
                    })
                });
            if found.is_none() {
                bail!("No mapped window matched `{spec}`");
            }
            found.cloned()
        }
        None => windows.iter().find(|w| w.focused).cloned(),
    })
}

fn step_delay_ms(args: &Value) -> u64 {
    args.get("step_delay_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_STEP_DELAY_MS)
        .min(2000)
}

/// Append `extra` to the first text block of `content`.
fn text_content(text: String) -> Vec<Value> {
    vec![json!({ "type": "text", "text": text })]
}

fn append_text(content: &mut Vec<Value>, extra: &str) {
    if let Some(Value::String(t)) = content.first_mut().and_then(|c| c.get_mut("text")) {
        t.push('\n');
        t.push_str(extra);
    } else {
        content.push(json!({ "type": "text", "text": extra }));
    }
}

/// Reject screen point `(x, y)` if it falls inside a window on a disallowed workspace
/// (protects multi-monitor setups where a disallowed workspace is visible on another monitor).
/// `visible` (workspaces shown on some monitor, when the backend knows them): windows on hidden
/// workspaces can't receive a click, so they never block one.
fn point_block_reason(
    allowed: &[String],
    windows: &[WindowInfo],
    visible: Option<&[String]>,
    x: i32,
    y: i32,
) -> Option<String> {
    if allowed.is_empty() {
        return None;
    }
    let shown = |w: &&WindowInfo| visible.is_none_or(|v| v.contains(&w.workspace));
    let in_allowed = windows
        .iter()
        .filter(shown)
        .any(|w| allowed.contains(&w.workspace) && w.rect.contains(x, y));
    if in_allowed {
        return None;
    }
    windows
        .iter()
        .filter(shown)
        .find(|w| !allowed.contains(&w.workspace) && w.rect.contains(x, y))
        .map(|w| {
            format!(
                "Input blocked: coordinate ({x}, {y}) targets window {} on workspace {} (allowed: {})",
                w.class,
                w.workspace,
                allowed_list(allowed)
            )
        })
}

/// Normalize `ViewOpts` for diff comparison by masking `coords`, so toggling `include_screenshot`
/// (which defaults `coords` to `true`) does not discard the previous diff baseline.
fn normalized_view_opts(opts: &ViewOpts) -> ViewOpts {
    let mut norm = opts.clone();
    norm.coords = false;
    norm
}

/// What the steps of a batch or lane did.
struct StepRun {
    report: String,
    /// Why it stopped early.
    failure: Option<String>,
    /// Failed steps it went on after (`stop_on_error: false`).
    failed: usize,
    executed: usize,
    /// Ended by the panic stop.
    stopped: bool,
    last_was_bg: bool,
    auto_watch: Option<a11y_events::SettleWatch>,
    /// Published until the observation is done.
    _activity: Option<activity::ActivityGuard>,
}

/// Element names by `(bus, path)`.
type NamesByNode = HashMap<(String, String), String>;

/// What the previous snapshot printed, used for diff snapshots.
#[derive(Clone)]
struct PrevView {
    window_key: String,
    view_opts: ViewOpts,
    /// Effective modal/root scope of that view (`View::scope_note`), empty when unscoped.
    scope_key: String,
    lines: Vec<Line>,
}

/// Baseline lines for a diff and whether the effective scope changed since the last snapshot
/// (a scope change, e.g. a modal closing, must print a full view instead of a giant diff).
fn diff_baseline<'a>(
    prev: Option<&'a PrevView>,
    window_key: &str,
    view_opts: &ViewOpts,
    scope_key: &str,
) -> (Option<&'a [Line]>, bool) {
    let norm = normalized_view_opts(view_opts);
    let Some(p) = prev.filter(|p| p.window_key == window_key && p.view_opts == norm) else {
        return (None, false);
    };
    if p.scope_key != scope_key {
        return (None, true);
    }
    (Some(p.lines.as_slice()), false)
}

/// Input state protected by [`SharedDaemon::input_lock`]: virtual input device, last agent-placed
/// pointer position, and clipboard paste/restore sequencing. Changing it takes exclusive access.
#[derive(Default)]
pub struct InputState {
    uinput: Option<UinputDriver>,
    last_pointer_pos: Option<(i32, i32)>,
}

#[cfg(test)]
type FakeUinputHook = Box<dyn FnMut(&str) + Send>;

#[cfg(test)]
#[derive(Default)]
pub(super) struct FakeUinput {
    pub log: Vec<String>,
    pub on_action: Option<FakeUinputHook>,
    pub cursor: Option<Arc<std::sync::Mutex<(i32, i32)>>>,
}

impl InputState {
    async fn ensure_uinput_raw(&mut self, daemon: &SharedDaemon) -> Result<&mut UinputDriver> {
        let bounds = daemon.desktop_bounds_cached().await?;
        let needs_init = self
            .uinput
            .as_ref()
            .is_none_or(|drv| drv.bounds() != bounds);
        if needs_init {
            let mut driver = UinputDriver::new(bounds).await?;
            driver.set_stop_dir(daemon.activity.dir().to_path_buf());
            self.uinput = Some(driver);
        }
        Ok(self.uinput.as_mut().expect("uinput initialized above"))
    }

    #[cfg(test)]
    fn try_fake_uinput(
        daemon: &SharedDaemon,
        entry: &str,
        move_cursor: Option<(i32, i32)>,
    ) -> bool {
        let mut guard = daemon.fake_uinput.lock().unwrap_or_else(|e| e.into_inner());
        let Some(fake) = guard.as_mut() else {
            return false;
        };
        if let (Some(cur), Some(pos)) = (&fake.cursor, move_cursor) {
            *cur.lock().unwrap_or_else(|e| e.into_inner()) = pos;
        }
        fake.log.push(entry.to_string());
        if let Some(cb) = fake.on_action.as_mut() {
            cb(entry);
        }
        true
    }

    pub(super) async fn press(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
        }
        #[cfg(test)]
        if Self::try_fake_uinput(daemon, &format!("press:{button:?}:{x},{y}"), Some((x, y))) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon)
            .await?
            .press(x, y, button)
            .await
    }

    pub(super) async fn double_click(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
        }
        #[cfg(test)]
        if Self::try_fake_uinput(
            daemon,
            &format!("double_click:{button:?}:{x},{y}"),
            Some((x, y)),
        ) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon)
            .await?
            .double_click(x, y, button)
            .await
    }

    pub(super) async fn long_press(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        x: i32,
        y: i32,
        button: MouseButton,
        duration_ms: u64,
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
        }
        #[cfg(test)]
        if Self::try_fake_uinput(
            daemon,
            &format!("long_press:{button:?}:{x},{y}:{duration_ms}"),
            Some((x, y)),
        ) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon)
            .await?
            .long_press(x, y, button, duration_ms)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn drag(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        steps: u32,
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
        }
        #[cfg(test)]
        if Self::try_fake_uinput(
            daemon,
            &format!("drag:{x1},{y1}->{x2},{y2}:{steps}"),
            Some((x2, y2)),
        ) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon)
            .await?
            .drag(x1, y1, x2, y2, steps)
            .await
    }

    pub(super) async fn scroll(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        pos: Option<(i32, i32)>,
        dx: i32,
        dy: i32,
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
        }
        #[cfg(test)]
        if Self::try_fake_uinput(daemon, &format!("scroll:{pos:?}:{dx},{dy}"), pos) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon)
            .await?
            .scroll(pos, dx, dy)
            .await
    }

    pub(super) async fn type_ascii(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        text: &str,
        delay_ms: u64,
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
            if let Some(ho) = daemon.screen_requests.active_handover() {
                check_handover_ascii_with_bindings(text, &ho.bindings)?;
            }
        }
        #[cfg(test)]
        if Self::try_fake_uinput(daemon, &format!("type:{text}"), None) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon)
            .await?
            .type_ascii(text, delay_ms)
            .await
    }

    pub(super) async fn hotkey(
        &mut self,
        daemon: &SharedDaemon,
        in_lease: bool,
        keys: &[String],
    ) -> Result<()> {
        if !in_lease {
            daemon.check_no_pending_screen_request()?;
            if let Some(ho) = daemon.screen_requests.active_handover() {
                check_handover_keys_with_bindings(keys, &ho.bindings)?;
            }
        }
        #[cfg(test)]
        if Self::try_fake_uinput(daemon, &format!("hotkey:{}", keys.join("+")), None) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon).await?.hotkey(keys).await
    }

    /// Put the pointer back to `(x, y)` during lease restoration (bypasses pending-request block).
    pub(super) async fn move_pointer_for_restore(
        &mut self,
        daemon: &SharedDaemon,
        x: i32,
        y: i32,
    ) -> Result<()> {
        #[cfg(test)]
        if Self::try_fake_uinput(daemon, &format!("restore_pointer:{x},{y}"), Some((x, y))) {
            return Ok(());
        }
        self.ensure_uinput_raw(daemon).await?.move_to(x, y)
    }

    pub fn last_pointer_pos(&self) -> Option<(i32, i32)> {
        self.last_pointer_pos
    }

    fn record_pointer(&mut self, daemon: &SharedDaemon, x: i32, y: i32) {
        self.last_pointer_pos = Some((x, y));
        daemon.set_last_agent_pointer(x, y);
    }
}

/// Daemon-wide shared state across concurrent client connections: compositor backend, AT-SPI2
/// connection, input lock (`uinput` + last pointer pos + clipboard sequencing),
/// desktop bounds cache, activity publisher, session-lock guard, and workspace allow-list.
pub struct SharedDaemon {
    pub(super) backend: Box<dyn CompositorBackend>,
    a11y: tokio::sync::Mutex<Option<A11yClient>>,
    a11y_available_override: std::sync::Mutex<Option<bool>>,
    /// Exclusive for real input, focus changes and leases; shared by background actions (see
    /// [`input_access`]).
    pub(super) input_lock: tokio::sync::RwLock<InputState>,
    app_turns: AppTurns,
    background_actions: BackgroundActions,
    /// Held while checking whether a background action's app took focus, and giving it back.
    focus_back: tokio::sync::Mutex<()>,
    last_agent_pointer: std::sync::Mutex<Option<(i32, i32)>>,
    bounds_cache: tokio::sync::Mutex<Option<(Rect, Instant)>>,
    pub(super) activity: ActivityTracker,
    lock_guard: std::sync::RwLock<Arc<SessionLockGuard>>,
    pub(super) read_only: bool,
    allowed_workspaces: std::sync::RwLock<Vec<String>>,
    /// `--vision-only`: snapshots carry only a screenshot and input takes only coordinates.
    vision_only: std::sync::atomic::AtomicBool,
    /// Per-daemon screen-request coordinator (`desktop_request_screen`).
    pub(crate) screen_requests: screen_request::ScreenRequestManager,
    /// Per-daemon event subscription broker (`desktop/subscribe`, `notifications/desktop/event`).
    pub(crate) events: events::EventBroker,
    /// Per-daemon companion canvas coordinator (`overlay_*` tools over `overlay.sock`).
    pub(crate) canvas: canvas::CanvasManager,
    /// Learned per-app measurement profiles (`~/.local/state/linux-desktop-mcp/profiles.json`).
    pub(crate) profiles: ProfileStore,
    /// Max duration (ms) for an approved screen lease (`--lease-max-ms`, clamped 1..=30000).
    lease_max_ms: AtomicU64,
    /// `--confirm-before`: lowercase button labels whose clicks need the user's approval first.
    confirm_before: std::sync::RwLock<Vec<String>>,
    devtools_ports: std::sync::RwLock<Vec<u16>>,
    /// `--terminals` (see [`terminal`]).
    terminals: terminal::Config,
    next_session_id: AtomicU64,
    /// Test seam: maps returned by successive fresh/snapshot walks (the last one repeats).
    #[cfg(test)]
    fake_walks: std::sync::Mutex<std::collections::VecDeque<ElementMap>>,
    /// Test seam: raw tesseract TSV returned instead of spawning `tesseract`.
    #[cfg(test)]
    fake_ocr_tsv: std::sync::Mutex<Option<String>>,
    /// Test seam: deterministic in-memory AT-SPI Action / Selection / GrabFocus / EditableText mock.
    #[cfg(test)]
    fake_atspi: std::sync::Mutex<Option<FakeAtspi>>,
    /// Test seam: deterministic in-memory uinput mock (avoids opening `/dev/uinput`).
    #[cfg(test)]
    fake_uinput: std::sync::Mutex<Option<FakeUinput>>,
    /// Test seam: synthetic event stream for `settle: "auto"` quiet-detector tests.
    #[cfg(test)]
    fake_settle_rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<()>>>,
    /// Test seam: synthetic AT-SPI event receivers consumed by successive background actions.
    #[cfg(test)]
    fake_bg_event_rxs:
        std::sync::Mutex<std::collections::VecDeque<tokio::sync::mpsc::Receiver<()>>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(super) struct FakeAtspiNode {
    pub actions: Vec<String>,
    pub action_succeeds: bool,
    pub parent_selection: bool,
    /// Implements `Component` (GrabFocus works).
    pub grab_focus: bool,
    /// Implements `EditableText`.
    pub editable: bool,
    pub text: String,
    /// Optional checked state for radio buttons / check boxes in tests.
    pub checked: Option<bool>,
    /// Current accessible name, where a test reads it again after an action.
    pub name: Option<String>,
    /// A successful action flips `checked`.
    pub toggles: bool,
    /// Writes report success and change nothing.
    pub ignores_writes: bool,
    /// A dropdown's options.
    pub options: Vec<String>,
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct FakeAtspi {
    pub nodes: std::collections::HashMap<String, FakeAtspiNode>,
    pub log: Vec<String>,
}

impl SharedDaemon {
    pub fn new(read_only: bool) -> Result<Arc<Self>> {
        let backend = detect_backend()?;
        Ok(Self::with_backend(backend, read_only))
    }

    pub fn with_backend(backend: Box<dyn CompositorBackend>, read_only: bool) -> Arc<Self> {
        #[cfg(test)]
        let profiles = ProfileStore::disabled();
        #[cfg(not(test))]
        let profiles = ProfileStore::load(profiles::default_profiles_path());
        Self::with_state_dir_and_profiles(backend, read_only, activity::state_dir(), profiles)
    }

    pub fn with_state_dir(
        backend: Box<dyn CompositorBackend>,
        read_only: bool,
        state_dir: PathBuf,
    ) -> Arc<Self> {
        let profiles = ProfileStore::load(state_dir.join("profiles.json"));
        Self::with_state_dir_and_profiles(backend, read_only, state_dir, profiles)
    }

    fn with_state_dir_and_profiles(
        backend: Box<dyn CompositorBackend>,
        read_only: bool,
        state_dir: PathBuf,
        profiles: ProfileStore,
    ) -> Arc<Self> {
        #[cfg(not(test))]
        let guard = SessionLockGuard::system();
        #[cfg(test)]
        let guard = SessionLockGuard::with_probe(
            Arc::new(crate::session_lock::StaticLockProbe(
                crate::session_lock::LockState::Unlocked,
            )),
            Duration::ZERO,
        );
        Arc::new(Self {
            backend,
            a11y: tokio::sync::Mutex::new(None),
            a11y_available_override: std::sync::Mutex::new(None),
            input_lock: tokio::sync::RwLock::new(InputState::default()),
            app_turns: AppTurns::default(),
            background_actions: BackgroundActions::default(),
            focus_back: tokio::sync::Mutex::new(()),
            last_agent_pointer: std::sync::Mutex::new(None),
            bounds_cache: tokio::sync::Mutex::new(None),
            activity: ActivityTracker::new(state_dir, read_only, false, false),
            lock_guard: std::sync::RwLock::new(Arc::new(guard)),
            read_only,
            allowed_workspaces: std::sync::RwLock::new(Vec::new()),
            vision_only: std::sync::atomic::AtomicBool::new(false),
            screen_requests: screen_request::ScreenRequestManager::new(),
            events: events::EventBroker::new(),
            canvas: canvas::CanvasManager::new(),
            profiles,
            lease_max_ms: AtomicU64::new(screen_request::DEFAULT_LEASE_MAX_MS),
            confirm_before: std::sync::RwLock::new(Vec::new()),
            devtools_ports: Default::default(),
            terminals: terminal::Config::default(),
            next_session_id: AtomicU64::new(1),
            #[cfg(test)]
            fake_walks: Default::default(),
            #[cfg(test)]
            fake_ocr_tsv: std::sync::Mutex::new(None),
            #[cfg(test)]
            fake_atspi: std::sync::Mutex::new(None),
            #[cfg(test)]
            fake_uinput: std::sync::Mutex::new(None),
            #[cfg(test)]
            fake_settle_rx: std::sync::Mutex::new(None),
            #[cfg(test)]
            fake_bg_event_rxs: Default::default(),
        })
    }

    /// Enable or disable learned per-app measurement profiles (`--no-profiles`).
    pub fn set_profiles_enabled(&self, enabled: bool) {
        self.profiles.set_enabled(enabled);
    }

    pub fn profiles_enabled(&self) -> bool {
        self.profiles.is_enabled()
    }

    #[cfg(test)]
    pub(super) fn push_fake_bg_event_rx(&self, rx: tokio::sync::mpsc::Receiver<()>) {
        self.fake_bg_event_rxs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(rx);
    }

    #[cfg(test)]
    fn pop_fake_bg_event_rx(&self) -> Option<tokio::sync::mpsc::Receiver<()>> {
        self.fake_bg_event_rxs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    /// Restrict input to windows on these workspaces (`serve --allow-workspace`).
    /// Comma-separated entries (e.g. `"9,10"`) are split automatically. Empty = off.
    pub fn set_vision_only(&self, on: bool) {
        self.vision_only
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn vision_only(&self) -> bool {
        self.vision_only.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_lease_max_ms(&self, ms: u64) {
        let clamped = ms.clamp(1, screen_request::HARD_LEASE_MAX_MS);
        self.lease_max_ms.store(clamped, Ordering::Relaxed);
    }

    pub fn lease_max(&self) -> Duration {
        Duration::from_millis(self.lease_max_ms.load(Ordering::Relaxed))
    }

    /// Set the `--confirm-before` labels (`|`- or `,`-separated, case-insensitive).
    /// `--terminals`: the programs `desktop_terminal` may use.
    pub fn set_terminals(&self, terminals: terminal::Terminals) {
        self.terminals.set(terminals);
    }

    pub fn set_confirm_before(&self, spec: &str) {
        let labels: Vec<String> = spec
            .split(['|', ','])
            .map(|l| l.trim().to_lowercase())
            .filter(|l| !l.is_empty())
            .collect();
        *self
            .confirm_before
            .write()
            .unwrap_or_else(|e| e.into_inner()) = labels;
    }

    /// `--devtools-port`: the loopback ports `desktop_tab` may use. Empty = no such tool.
    pub fn set_devtools_ports(&self, ports: Vec<u16>) {
        *self
            .devtools_ports
            .write()
            .unwrap_or_else(|e| e.into_inner()) = ports;
    }

    pub(super) fn devtools_ports(&self) -> Vec<u16> {
        self.devtools_ports
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn confirm_before(&self) -> Vec<String> {
        self.confirm_before
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Refuse real (uinput) input while any screen request is waiting for the user to answer.
    pub fn check_no_pending_screen_request(&self) -> Result<()> {
        if self.screen_requests.has_pending(self) {
            bail!("{}", screen_request::PENDING_REAL_INPUT_BLOCK);
        }
        Ok(())
    }

    pub fn set_allowed_workspaces(&self, workspaces: Vec<String>) {
        let parsed = workspaces
            .into_iter()
            .flat_map(|w| {
                w.split(',')
                    .map(|part| part.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .filter(|w| !w.is_empty())
            .collect();
        *self
            .allowed_workspaces
            .write()
            .unwrap_or_else(|e| e.into_inner()) = parsed;
    }

    pub fn allowed_workspaces(&self) -> Vec<String> {
        self.allowed_workspaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Override AT-SPI2 availability reported in `capabilities.desktop.backgroundInput`
    /// (used by deterministic tests running without a live D-Bus session).
    pub fn set_a11y_available_override(&self, available: Option<bool>) {
        *self
            .a11y_available_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = available;
    }

    /// Replace the session-lock guard (used by deterministic tests running independently of the
    /// host desktop's live screen locker).
    pub fn set_lock_guard(&self, guard: SessionLockGuard) {
        *self.lock_guard.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(guard);
    }

    #[cfg(test)]
    pub(super) fn set_fake_walks(&self, maps: Vec<ElementMap>) {
        *self.fake_walks.lock().unwrap_or_else(|e| e.into_inner()) = maps.into();
    }

    #[cfg(test)]
    pub(super) fn pop_fake_walk(&self) -> Option<ElementMap> {
        let mut guard = self.fake_walks.lock().unwrap_or_else(|e| e.into_inner());
        guard.pop_front().inspect(|m| {
            if guard.is_empty() {
                guard.push_back(m.clone());
            }
        })
    }

    #[cfg(test)]
    pub(super) fn set_fake_ocr_tsv(&self, tsv: Option<String>) {
        *self.fake_ocr_tsv.lock().unwrap_or_else(|e| e.into_inner()) = tsv;
    }

    #[cfg(test)]
    pub(super) fn set_fake_atspi(&self, fake: FakeAtspi) {
        *self.fake_atspi.lock().unwrap_or_else(|e| e.into_inner()) = Some(fake);
    }

    #[cfg(test)]
    pub(super) fn has_fake_atspi(&self) -> bool {
        self.fake_atspi.lock().unwrap().is_some()
    }

    #[cfg(test)]
    pub(super) fn fake_atspi_log(&self) -> Vec<String> {
        self.fake_atspi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|f| f.log.clone())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn fake_ocr_tsv(&self) -> Option<String> {
        self.fake_ocr_tsv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(super) fn set_fake_uinput(&self, fake: FakeUinput) {
        *self.fake_uinput.lock().unwrap_or_else(|e| e.into_inner()) = Some(fake);
    }

    #[cfg(test)]
    pub(super) fn fake_uinput_log(&self) -> Vec<String> {
        self.fake_uinput
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|f| f.log.clone())
            .unwrap_or_default()
    }

    fn lock_guard(&self) -> Arc<SessionLockGuard> {
        Arc::clone(&*self.lock_guard.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn last_agent_pointer(&self) -> Option<(i32, i32)> {
        *self
            .last_agent_pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set_last_agent_pointer(&self, x: i32, y: i32) {
        *self
            .last_agent_pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((x, y));
    }

    /// Publish `state-<pid>.json` so the overlay / `status` can see this process, optionally
    /// auto-spawning the border overlay on first activity. Call inside the tokio runtime.
    pub fn enable_activity(&self, spawn_overlay: bool) {
        if self.on_virtual_screen() {
            self.activity.set_own_screen();
        }
        self.activity.set_publish(true);
        self.activity.set_spawn_overlay(spawn_overlay);
    }

    /// Read whether an AT-SPI element currently has the `checked` state (checks `fake_atspi` in
    /// unit tests, otherwise queries AT-SPI2).
    async fn element_checked(&self, bus: &str, path: &str) -> Option<bool> {
        #[cfg(test)]
        if let Some(fake) = self
            .fake_atspi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return fake.nodes.get(path).and_then(|n| n.checked);
        }
        let a11y = self.ensure_a11y().await.ok()?;
        a11y.element_brief(bus, path).await.map(|b| b.checked)
    }

    /// Action names of an AT-SPI element, empty when they can't be read.
    async fn element_actions(&self, bus: &str, path: &str) -> Vec<String> {
        #[cfg(test)]
        if let Some(fake) = self
            .fake_atspi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return fake
                .nodes
                .get(path)
                .map(|n| n.actions.clone())
                .unwrap_or_default();
        }
        match self.ensure_a11y().await {
            Ok(a11y) => a11y.list_actions(bus, path).await,
            Err(_) => Vec::new(),
        }
    }

    /// The current name of an AT-SPI element, `None` when it can't be read.
    async fn element_name(&self, bus: &str, path: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(fake) = self
            .fake_atspi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return fake.nodes.get(path).and_then(|n| n.name.clone());
        }
        let a11y = self.ensure_a11y().await.ok()?;
        a11y.element_brief(bus, path).await.map(|b| b.name)
    }

    /// Remove this process's activity state file and approval socket (clean shutdown).
    pub fn shutdown(&self) {
        self.canvas.shutdown();
        self.events.shutdown();
        self.screen_requests.shutdown(self.activity.dir());
        self.activity.shutdown();
    }

    fn alloc_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) async fn ensure_a11y(&self) -> Result<A11yClient> {
        let mut guard = self.a11y.lock().await;
        if let Some(client) = &*guard {
            return Ok(client.clone());
        }
        let client = A11yClient::connect().await?;
        *guard = Some(client.clone());
        Ok(client)
    }

    pub(super) async fn invalidate_a11y(&self) {
        *self.a11y.lock().await = None;
    }

    async fn a11y_available(&self) -> bool {
        if let Some(ov) = *self
            .a11y_available_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return ov;
        }
        #[cfg(test)]
        if !self
            .fake_walks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return true;
        }
        #[cfg(test)]
        if self
            .fake_atspi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return true;
        }
        self.ensure_a11y().await.is_ok()
    }

    /// Whether `settle: "auto"` event-driven settling is available on this daemon.
    async fn event_settle_available(&self) -> bool {
        !self.vision_only() && self.a11y_available().await
    }

    #[cfg(test)]
    fn set_fake_settle_rx(&self, rx: tokio::sync::mpsc::Receiver<()>) {
        *self
            .fake_settle_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(rx);
    }

    #[cfg(test)]
    fn take_fake_settle_rx(&self) -> Option<tokio::sync::mpsc::Receiver<()>> {
        self.fake_settle_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(super) async fn try_press_atspi(
        &self,
        bus: &str,
        path: &str,
        explicit_action: Option<&str>,
        allow_selection: bool,
        allow_menu: bool,
        prefer_parent_first: bool,
    ) -> std::result::Result<Option<PressViaAtspi>, String> {
        #[cfg(test)]
        {
            let mut guard = self.fake_atspi.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(fake) = guard.as_mut() {
                let node = fake.nodes.get(path).cloned().unwrap_or_default();
                if let Some((idx, chosen)) =
                    crate::a11y::choose_press_action(&node.actions, explicit_action, None)?
                {
                    if node.action_succeeds {
                        fake.log.push(format!("action:{path}:{idx}:{chosen}"));
                        if node.toggles
                            && let Some(n) = fake.nodes.get_mut(path)
                        {
                            n.checked = n.checked.map(|c| !c);
                        }
                        return Ok(Some(PressViaAtspi::Action(chosen)));
                    }
                    if explicit_action.is_some() {
                        return Err(format!(
                            "AT-SPI action `{chosen}` (index {idx}) returned false"
                        ));
                    }
                }
                if explicit_action.is_none() && allow_selection && node.parent_selection {
                    fake.log.push(format!("select_child:{path}"));
                    return Ok(Some(PressViaAtspi::Selection));
                }
                return Ok(None);
            }
        }

        match self.ensure_a11y().await {
            Ok(a11y) => {
                a11y.do_named_or_press_action(
                    bus,
                    path,
                    explicit_action,
                    allow_selection,
                    allow_menu,
                    prefer_parent_first,
                )
                .await
            }
            Err(err) => {
                if let Some(act) = explicit_action {
                    Err(format!(
                        "AT-SPI bus unavailable for action `{act}`: {err:#}"
                    ))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// `Component.GrabFocus` on `(bus, path)`; `Err` is the refusal reason (no prefix).
    pub(super) async fn try_grab_focus(
        &self,
        bus: &str,
        path: &str,
    ) -> std::result::Result<(), String> {
        #[cfg(test)]
        {
            let mut guard = self.fake_atspi.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(fake) = guard.as_mut() {
                let node = fake.nodes.get(path).cloned().unwrap_or_default();
                if !node.grab_focus {
                    return Err("element does not implement AT-SPI Component (GrabFocus)".into());
                }
                fake.log.push(format!("grab_focus:{path}"));
                return Ok(());
            }
        }
        match self.ensure_a11y().await {
            Ok(a11y) => a11y.grab_focus(bus, path).await,
            Err(err) => Err(format!("AT-SPI bus unavailable: {err:#}")),
        }
    }

    /// `EditableText` write on `(bus, path)`; `Err` is the refusal reason (no prefix).
    pub(super) async fn try_write_text(
        &self,
        bus: &str,
        path: &str,
        text: &str,
        replace: bool,
    ) -> std::result::Result<(), String> {
        #[cfg(test)]
        {
            let mut guard = self.fake_atspi.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(fake) = guard.as_mut() {
                let node = fake.nodes.get(path).cloned().unwrap_or_default();
                if !node.editable {
                    return Err("element does not implement AT-SPI EditableText".into());
                }
                if replace {
                    fake.log.push(format!("set_text:{path}:{text}"));
                    if let Some(n) = fake.nodes.get_mut(path)
                        && !n.ignores_writes
                    {
                        n.text = text.to_string();
                    }
                } else {
                    fake.log.push(format!("insert_text:{path}:{text}"));
                    if let Some(n) = fake.nodes.get_mut(path) {
                        n.text.push_str(text);
                    }
                }
                return Ok(());
            }
        }
        match self.ensure_a11y().await {
            Ok(a11y) => a11y.write_editable_text(bus, path, text, replace).await,
            Err(err) => Err(format!("AT-SPI bus unavailable: {err:#}")),
        }
    }

    async fn cursor_query_available(&self) -> bool {
        self.backend.cursor_pos().await.ok().flatten().is_some()
    }

    pub(super) async fn desktop_bounds_cached(&self) -> Result<Rect> {
        {
            let guard = self.bounds_cache.lock().await;
            if let Some((bounds, updated_at)) = *guard
                && updated_at.elapsed() < BOUNDS_CACHE_TTL
            {
                return Ok(bounds);
            }
        }
        let new_bounds = self.backend.desktop_bounds().await?;
        *self.bounds_cache.lock().await = Some((new_bounds, Instant::now()));
        Ok(new_bounds)
    }

    pub(super) async fn store_bounds(&self, bounds: Rect) {
        *self.bounds_cache.lock().await = Some((bounds, Instant::now()));
    }

    pub(super) async fn peek_cached_bounds(&self) -> Option<(Rect, Instant)> {
        *self.bounds_cache.lock().await
    }

    /// Whether the agent has a screen of its own instead of the user's desktop.
    pub(crate) fn on_virtual_screen(&self) -> bool {
        self.backend.is_virtual_screen()
    }

    fn can_launch(&self) -> bool {
        self.on_virtual_screen() && !self.read_only
    }

    pub(super) async fn require_writable(&self, tool: &str) -> Result<()> {
        if self.read_only {
            bail!("Read-only mode: tool `{tool}` is blocked (server started with --read-only)");
        }
        self.activity.check_stop()?;
        self.lock_guard().check_unlocked().await?;
        Ok(())
    }

    /// Enforce `--allow-workspace`: input needs the focused window on an allowed workspace;
    /// `desktop_focus` needs every window its selector matches on an allowed workspace.
    pub(super) async fn check_workspace_with(
        &self,
        tool: &str,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
    ) -> Result<()> {
        let allowed = self.allowed_workspaces();
        if allowed.is_empty() {
            return Ok(());
        }
        // `pointer:false` calls are checked against the window that owns the target element
        // (`ClientSession::check_target_window`), not against the focused window.
        if is_background_call(tool, args) {
            return Ok(());
        }
        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.backend.list_windows().await?;
                &owned
            }
        };
        let element_focus = args.get("element_id").is_some_and(|v| !v.is_null())
            || args.get("target").is_some_and(|v| !v.is_null());
        let reason = if tool == "desktop_focus" && !element_focus {
            let spec = args.get("window_id").and_then(Value::as_str).unwrap_or("");
            focus_block_reason(&allowed, windows, spec)
        } else {
            input_block_reason(&allowed, windows)
        };
        match reason {
            Some(r) => bail!("{r}"),
            None => Ok(()),
        }
    }

    /// Verify a resolved screen coordinate `(x, y)` does not target a disallowed workspace window.
    pub(super) async fn check_point_workspace(
        &self,
        x: i32,
        y: i32,
        prefetched: Option<&[WindowInfo]>,
    ) -> Result<()> {
        let allowed = self.allowed_workspaces();
        if allowed.is_empty() {
            return Ok(());
        }
        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.backend.list_windows().await?;
                &owned
            }
        };
        let visible = self.backend.visible_workspaces().await.ok().flatten();
        if let Some(reason) = point_block_reason(&allowed, windows, visible.as_deref(), x, y) {
            bail!("{reason}");
        }
        Ok(())
    }

    /// Listen on `socket_path` (`0600`, `SO_PEERCRED`), spawning an isolated [`ClientSession`]
    /// task per connection up to [`MAX_CONCURRENT_SESSIONS`] (32).
    pub async fn run_unix_socket(self: &Arc<Self>, socket_path: &Path) -> Result<()> {
        if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let strict = parent == fallback_socket_dir()
                || parent
                    .to_string_lossy()
                    .starts_with("/tmp/linux-desktop-mcp-");
            prepare_socket_dir(parent, strict)?;
        }
        remove_stale_socket(socket_path)?;

        let listener = UnixListener::bind(socket_path)
            .with_context(|| format!("Failed to bind UNIX socket at {}", socket_path.display()))?;
        let _socket_guard = SocketGuard(socket_path.to_path_buf());
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to chmod 0600 {}", socket_path.display()))?;
        if self.activity.publishing() {
            self.screen_requests.start_approve_listener(self);
        }
        eprintln!(
            "linux-desktop-mcp daemon listening on {} (backend={}, read_only={})",
            socket_path.display(),
            self.backend.name(),
            self.read_only
        );

        let expected_uid = current_uid();
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_SESSIONS));
        let mut sessions: JoinSet<()> = JoinSet::new();

        loop {
            let accepted = tokio::select! {
                res = listener.accept() => res,
                Some(_) = sessions.join_next(), if !sessions.is_empty() => continue,
            };

            let (stream, _) = match accepted {
                Ok(conn) => conn,
                Err(err) => {
                    eprintln!("linux-desktop-mcp: accept error (continuing): {err}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
            };

            // Verify peer UID via SO_PEERCRED before reading or writing a single byte.
            let peer_pid = match stream.peer_cred() {
                Ok(cred) if cred.uid() == expected_uid => cred.pid(),
                Ok(cred) => {
                    eprintln!(
                        "linux-desktop-mcp: rejected socket connection from uid {} (expected {})",
                        cred.uid(),
                        expected_uid
                    );
                    continue;
                }
                Err(err) => {
                    eprintln!("linux-desktop-mcp: failed reading peer_cred: {err}");
                    continue;
                }
            };

            let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                sessions.spawn(async move {
                    let (_, mut writer) = stream.into_split();
                    let mut out_buf = Vec::with_capacity(256);
                    let resp = json_rpc_error(
                        Value::Null,
                        -32000,
                        &format!("Too many sessions (limit: {MAX_CONCURRENT_SESSIONS})"),
                    );
                    let _ = tokio::time::timeout(
                        SOCKET_WRITE_TIMEOUT,
                        write_json_line_buf(&mut writer, &resp, &mut out_buf),
                    )
                    .await;
                    let _ = writer.shutdown().await;
                });
                continue;
            };

            let mut session = ClientSession::new(Arc::clone(self), "socket-client");
            session.peer = Some(peer_pid);
            sessions.spawn(async move {
                let _permit = permit;
                session.serve_unix_stream(stream).await;
            });
        }
    }
}

/// Per-connection client session holding isolated `eNN` element IDs, diff snapshot baseline,
/// screenshot transform, and client identity.
pub struct ClientSession {
    pub(super) daemon: Arc<SharedDaemon>,
    session_id: u64,
    client_name: String,
    pub(super) elements: ElementMap,
    /// When and how completely `elements` was read.
    last_read: Option<search::LastRead>,
    pub(super) ids: IdRegistry,
    pub(super) window_key: Option<String>,
    /// Window class of `window_key` (for learned app profile lookups without re-listing windows).
    window_class: Option<String>,
    prev_view: Option<PrevView>,
    pub(super) last_window_arg: Option<String>,
    /// Texts an `interactive_only` view left out, to name the new ones next time.
    hidden_text: Option<HashSet<String>>,
    /// Window and element names before a press outside the visible area.
    offscreen_before: Option<(String, NamesByNode)>,
    pub(super) last_shot: Option<ShotTransform>,
    /// Sampled 64-bit hash of the previous raw screenshot for `(window_key, hash)`, used to
    /// report `visual=changed|unchanged` on zero-AT-SPI2 windows (Swing/games/canvases).
    pub(super) last_frame_hash: Option<(String, u64)>,
    /// Set to `true` when `tool_type` via clipboard already waited for paste+restore settle.
    recent_paste_settled: bool,
    /// Milliseconds already waited by `pointer:false` `action_settle_ms` on the last step, so
    /// post-action `observe` does not stack another `settle_ms` on top of it.
    recent_action_settled_ms: u64,
    /// True when the last background step already ran an event-driven `settle: "auto"` watch.
    recent_action_event_settled: bool,
    /// Window this session last gave keyboard focus to (desktop_focus, auto mode, a click on one
    /// of its elements). Keys are refused while another window has focus.
    pub(super) key_window: Option<String>,
    /// Element IDs that appeared in this session's tool output: only these may be acted on, so a
    /// guessed ID cannot hit an element the agent never saw.
    pub(super) shown_ids: HashSet<String>,
    /// Labels of the last picture read: window, frame hash, labels. An unchanged window is not
    /// read again.
    label_cache: Option<(String, u64, labels::Labels)>,
    /// Input actions of this session, for `desktop_review`.
    journal: journal::Journal,
    /// Earlier titles of open windows (id -> titles, oldest first), so a window asked for by a
    /// title it had before (apps retitle: "Account" -> "LOADED") is still found.
    past_titles: HashMap<String, Vec<String>>,
    /// Held while a call that started as background input falls back to real input (auto
    /// mode): the overlay shows the controlling border, not the background badge.
    escalation: Option<activity::ActivityGuard>,
    /// True only for the ephemeral session executing an approved `desktop_request_screen` lease.
    in_screen_lease: bool,
    /// Set only for the short-lived session of one `desktop_batch` lane.
    lane: Option<lanes::Lane>,
    /// Short human summary of this session's most recent action (for the `handover` picker card).
    last_action_summary: String,
    /// When each open window was first listed in this session.
    first_seen: HashMap<String, tokio::time::Instant>,
    /// When this session's last real-input call started.
    last_input_start: Option<tokio::time::Instant>,
    /// When this session last touched the screen with real input (see [`SCREENSHOT_SETTLE`]).
    input_at: Option<tokio::time::Instant>,
    /// When the on-screen status was last set, or the agent last reminded of it.
    status_at: Option<tokio::time::Instant>,
    /// New windows already named to the agent by `desktop_status` `done`.
    reported_windows: HashSet<String>,
    /// The window the user was in when this session's current task first used real input.
    user_window: Option<UserPlace>,
    /// Windows this session's real input went to in the current task, latest last.
    agent_windows: Vec<AgentWindow>,
    /// Outbound notification queue for `desktop/subscribe` events (`None` for ephemeral lease sessions).
    event_channel: Option<Arc<events::SessionEventChannel>>,
    /// The connection of a socket client, to notice between two steps that it is gone.
    client: Option<Arc<std::os::fd::OwnedFd>>,
    /// The pid of a socket client (`None` for stdio, whose client is above this process).
    peer: Option<Option<i32>>,
}

impl Drop for ClientSession {
    fn drop(&mut self) {
        if !self.in_screen_lease && self.lane.is_none() {
            self.daemon
                .canvas
                .clear_session_on_disconnect(self.session_id);
            self.daemon.activity.clear_status(self.session_id);
            self.daemon.events.unregister_session(self.session_id);
            self.daemon
                .screen_requests
                .cancel_session_pending(&self.daemon, self.session_id);
        }
    }
}

impl ClientSession {
    pub fn new(daemon: Arc<SharedDaemon>, default_client_name: &str) -> Self {
        let session_id = daemon.alloc_session_id();
        daemon.screen_requests.register_session(session_id);
        let event_channel = Some(daemon.events.register_session(session_id));
        let cleaned = activity::sanitize_client_name(default_client_name);
        Self {
            daemon,
            session_id,
            client_name: if cleaned.is_empty() {
                "client".to_string()
            } else {
                cleaned
            },
            elements: ElementMap::default(),
            last_read: None,
            ids: IdRegistry::default(),
            window_key: None,
            window_class: None,
            prev_view: None,
            last_window_arg: None,
            hidden_text: None,
            offscreen_before: None,
            last_shot: None,
            last_frame_hash: None,
            recent_paste_settled: false,
            recent_action_settled_ms: 0,
            recent_action_event_settled: false,
            key_window: None,
            shown_ids: HashSet::new(),
            label_cache: None,
            journal: journal::Journal::default(),
            past_titles: HashMap::new(),
            escalation: None,
            in_screen_lease: false,
            lane: None,
            last_action_summary: String::new(),
            first_seen: HashMap::new(),
            last_input_start: None,
            input_at: None,
            status_at: None,
            reported_windows: HashSet::new(),
            user_window: None,
            agent_windows: Vec::new(),
            event_channel,
            client: None,
            peer: None,
        }
    }

    /// A short-lived session acting for session `session_id`.
    fn ephemeral(daemon: Arc<SharedDaemon>, session_id: u64, client_name: &str) -> Self {
        Self {
            daemon,
            session_id,
            client_name: client_name.to_string(),
            elements: ElementMap::default(),
            last_read: None,
            ids: IdRegistry::default(),
            window_key: None,
            window_class: None,
            prev_view: None,
            last_window_arg: None,
            hidden_text: None,
            offscreen_before: None,
            last_shot: None,
            last_frame_hash: None,
            recent_paste_settled: false,
            recent_action_settled_ms: 0,
            recent_action_event_settled: false,
            key_window: None,
            shown_ids: HashSet::new(),
            label_cache: None,
            journal: journal::Journal::default(),
            past_titles: HashMap::new(),
            escalation: None,
            // Until the caller says otherwise: dropping it must not end the real session.
            in_screen_lease: true,
            lane: None,
            last_action_summary: String::new(),
            first_seen: HashMap::new(),
            last_input_start: None,
            input_at: None,
            status_at: None,
            reported_windows: HashSet::new(),
            user_window: None,
            agent_windows: Vec::new(),
            event_channel: None,
            client: None,
            peer: None,
        }
    }

    /// Build a short-lived session seeded from a requesting session to execute an approved lease.
    pub(super) fn for_screen_lease(
        daemon: Arc<SharedDaemon>,
        seed: &screen_request::SessionSeed,
    ) -> Self {
        let mut s = Self::ephemeral(daemon, seed.session_id, &seed.client_name);
        s.elements = seed.elements.clone();
        s.window_key = Some(seed.window_id.clone());
        s.window_class = Some(seed.window_class.clone());
        s.last_window_arg = Some(seed.window_id.clone());
        s.last_shot = seed.last_shot;
        s.key_window = Some(seed.window_id.clone());
        s.shown_ids = seed.shown_ids.clone();
        s
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn client_name(&self) -> &str {
        &self.client_name
    }

    /// Whether the client has closed its connection for good. One that only ended its requests
    /// (`printf ... | nc -N -U`) still waits for the reply.
    fn client_gone(&self) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        self.client.as_ref().is_some_and(|fd| {
            let mut fds = [PollFd::new(fd, PollFlags::empty())];
            let now = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            poll(&mut fds, Some(&now)).is_ok()
                && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
        })
    }

    async fn serve_unix_stream(&mut self, stream: UnixStream) {
        self.client = std::os::fd::AsFd::as_fd(&stream)
            .try_clone_to_owned()
            .ok()
            .map(Arc::new);
        let (reader, writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line_buf = Vec::with_capacity(4096);
        let (resp_tx, resp_rx) = tokio::sync::mpsc::channel::<Value>(16);
        let ev_ch = self.event_channel.clone();
        let mut writer_task = tokio::spawn(run_session_writer(writer, resp_rx, ev_ch.clone()));

        loop {
            let line_res = read_bounded_line_with_partial_timeout(
                &mut reader,
                &mut line_buf,
                MAX_JSON_RPC_LINE_BYTES,
                Some(PARTIAL_LINE_TIMEOUT),
            )
            .await;
            let line = match line_res {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(err) => {
                    let resp = json_rpc_error(Value::Null, -32700, &format!("Read error: {err}"));
                    let _ = resp_tx.try_send(resp);
                    break;
                }
            };

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let req: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    let resp = json_rpc_error(Value::Null, -32700, &format!("Parse error: {err}"));
                    if resp_tx.send(resp).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            if let Some(resp) = self.handle_request(req).await
                && resp_tx.send(resp).await.is_err()
            {
                break;
            }
        }

        self.client = None;
        drop(resp_tx);
        if let Some(ch) = ev_ch {
            ch.close();
        }
        if tokio::time::timeout(SOCKET_WRITE_TIMEOUT, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
    }

    /// Run the newline-delimited JSON-RPC 2.0 MCP server over `stdin`/`stdout`.
    /// All diagnostic logs go to `stderr` to keep `stdout` strictly valid JSON-RPC.
    pub async fn run_stdio(&mut self) -> Result<()> {
        if self.daemon.activity.publishing() {
            self.daemon
                .screen_requests
                .start_approve_listener(&self.daemon);
        }
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        let mut reader = BufReader::new(stdin);
        let mut line_buf = Vec::with_capacity(4096);
        let (resp_tx, resp_rx) = tokio::sync::mpsc::channel::<Value>(16);
        let ev_ch = self.event_channel.clone();
        let mut writer_task = tokio::spawn(run_session_writer(stdout, resp_rx, ev_ch.clone()));

        while let Some(line) =
            read_bounded_line(&mut reader, &mut line_buf, MAX_JSON_RPC_LINE_BYTES)
                .await
                .context("Failed reading JSON-RPC line from stdin")?
        {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let req: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    let resp = json_rpc_error(Value::Null, -32700, &format!("Parse error: {err}"));
                    if resp_tx.send(resp).await.is_err() {
                        break;
                    }
                    continue;
                }
            };

            if let Some(resp) = self.handle_request(req).await
                && resp_tx.send(resp).await.is_err()
            {
                break;
            }
        }

        self.client = None;
        drop(resp_tx);
        if let Some(ch) = ev_ch {
            ch.close();
        }
        if tokio::time::timeout(SOCKET_WRITE_TIMEOUT, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }

        Ok(())
    }

    /// Process a single JSON-RPC 2.0 request or notification.
    /// Returns `None` for notifications (messages without an `id`).
    pub async fn handle_request(&mut self, mut req: Value) -> Option<Value> {
        let Some(obj) = req.as_object_mut() else {
            return Some(json_rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: expected JSON object",
            ));
        };

        let id = obj.remove("id");
        let method = match obj.remove("method") {
            Some(Value::String(m)) if !m.is_empty() => m,
            _ => {
                // Missing/non-string method is always Invalid Request (-32600).
                return Some(json_rpc_error(
                    id.unwrap_or(Value::Null),
                    -32600,
                    "Invalid Request: missing string `method`",
                ));
            }
        };
        let mut params = obj.remove("params").unwrap_or(Value::Null);

        // Notifications have no `id` and must not receive a response.
        let id = id?;

        let resp = match method.as_str() {
            "initialize" => {
                if let Some(raw_name) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
                    let clean = activity::sanitize_client_name(raw_name);
                    if !clean.is_empty() {
                        self.client_name = clean;
                    }
                }
                let (bg_input, cursor_query, overlay_canvas) = tokio::join!(
                    self.daemon.a11y_available(),
                    self.daemon.cursor_query_available(),
                    self.daemon.canvas.ensure_connected(&self.daemon),
                );
                let event_settle = bg_input && !self.daemon.vision_only();
                let allowed = self.daemon.allowed_workspaces();
                json_rpc_ok(
                    id,
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "desktopProtocol": DESKTOP_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools": {},
                            "desktop": {
                                "backend": self.daemon.backend.name(),
                                "readOnly": self.daemon.read_only,
                                "allowedWorkspaces": allowed,
                                "virtualScreen": self.daemon.on_virtual_screen(),
                                "backgroundInput": bg_input,
                                "cursorQuery": cursor_query,
                                "overlayCanvas": overlay_canvas,
                                "events": true,
                                "eventSettle": event_settle,
                                "launch": self.daemon.can_launch()
                            }
                        },
                        "serverInfo": {
                            "name": "linux-desktop-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": if self.daemon.on_virtual_screen() { VIRTUAL_SCREEN_INSTRUCTIONS } else { "Try background input once; if it does not take, use real input: a step request for a click or two, a handover for more. The user sees a status line while you work: say what you are doing with desktop_status when the step changes, and call it with done:true when the task is finished or you stop." }
                    }),
                )
            }
            "ping" => json_rpc_ok(id, json!({})),
            "desktop/subscribe" => match parse_event_topics(&params) {
                Ok(topics) => {
                    let active =
                        self.daemon
                            .events
                            .subscribe(&self.daemon, self.session_id, &topics);
                    json_rpc_ok(id, json!({ "topics": active }))
                }
                Err(msg) => json_rpc_error(id, -32602, msg),
            },
            "desktop/unsubscribe" => match parse_event_topics(&params) {
                Ok(topics) => {
                    let active = self.daemon.events.unsubscribe(self.session_id, &topics);
                    json_rpc_ok(id, json!({ "topics": active }))
                }
                Err(msg) => json_rpc_error(id, -32602, msg),
            },
            "tools/list" => {
                let mut list = tools::tool_definitions().clone();
                if let Some(l) = list.as_array_mut() {
                    if self.daemon.can_launch() {
                        l.push(tools::launch_tool_definition());
                    }
                    if !self.daemon.devtools_ports().is_empty() {
                        l.push(tab::tool_definition());
                    }
                }
                if self.daemon.terminals.enabled().any()
                    && let Some(l) = list.as_array_mut()
                {
                    l.push(terminal::tool_definition());
                }
                json_rpc_ok(id, json!({ "tools": list }))
            }
            "tools/call" => {
                let (name, args) = match params.as_object_mut() {
                    Some(p) => {
                        let name = match p.remove("name") {
                            Some(Value::String(s)) if !s.is_empty() => s,
                            _ => {
                                return Some(json_rpc_error(
                                    id,
                                    -32602,
                                    "Invalid params: missing string `name`",
                                ));
                            }
                        };
                        let args = match p.remove("arguments") {
                            None | Some(Value::Null) => Value::Object(Default::default()),
                            Some(v @ Value::Object(_)) => v,
                            Some(_) => {
                                return Some(json_rpc_error(
                                    id,
                                    -32602,
                                    "Invalid params: `arguments` must be a JSON object",
                                ));
                            }
                        };
                        (name, args)
                    }
                    None => {
                        return Some(json_rpc_error(
                            id,
                            -32602,
                            "Invalid params: expected object",
                        ));
                    }
                };

                match self.dispatch_tool(&name, &args).await {
                    Ok(content) => {
                        for item in &content {
                            if let Some(text) = item.get("text").and_then(Value::as_str) {
                                self.note_shown_ids(text);
                            }
                        }
                        json_rpc_ok(id, json!({ "content": content }))
                    }
                    Err(err) => {
                        let text = format!("{err:#}");
                        self.note_shown_ids(&text);
                        json_rpc_ok(
                            id,
                            json!({
                                "content": [{ "type": "text", "text": text }],
                                "isError": true
                            }),
                        )
                    }
                }
            }
            other => json_rpc_error(id, -32601, &format!("Method not found: {other}")),
        };

        Some(resp)
    }

    /// Remember the element IDs the agent has been shown (see [`ClientSession::shown_ids`]).
    fn note_shown_ids(&mut self, text: &str) {
        for id in element_ids_in(text) {
            if self.elements.get(id).is_some() {
                self.shown_ids.insert(id.to_string());
            }
        }
    }

    /// Refuse an `element_id` that exists but never appeared in this session's output.
    fn check_shown_id(&self, args: &Value) -> Result<()> {
        if let Some(id) = args.get("element_id").and_then(Value::as_str)
            && self.elements.get(id).is_some()
            && !self.shown_ids.contains(id)
        {
            bail!(
                "`{id}` was never shown to you in this session (IDs are not sequential: a guessed ID can be any element). Use an ID from a snapshot, or pass `target` with the element's name. No input was sent"
            );
        }
        Ok(())
    }

    async fn dispatch_tool(&mut self, name: &str, args: &Value) -> Result<Vec<Value>> {
        let windows = self.daemon.backend.list_windows().await.ok();
        let (args, note) = match &windows {
            Some(ws) => {
                remember_titles(&mut self.past_titles, ws);
                self.remember_first_seen(ws);
                match resolve_past_titles(&self.past_titles, ws, args) {
                    Some((rewritten, note)) => (std::borrow::Cow::Owned(rewritten), Some(note)),
                    None => (std::borrow::Cow::Borrowed(args), None),
                }
            }
            None => (std::borrow::Cow::Borrowed(args), None),
        };
        let real_input = activity::classify_tool(name, &args)
            == Some(activity::Activity::Controlling)
            && !is_background_call(name, &args);
        let started = tokio::time::Instant::now();
        // An earlier task that never said it was done: where the user was then is old news.
        if self
            .last_input_start
            .is_some_and(|t| started.duration_since(t) > USER_PLACE_MAX_AGE)
        {
            self.user_window = None;
            self.agent_windows.clear();
        }
        let user_place = (real_input && !self.in_screen_lease && self.user_window.is_none())
            .then(|| {
                windows
                    .as_deref()
                    .and_then(|ws| ws.iter().find(|w| w.focused))
            })
            .flatten()
            .map(|w| UserPlace {
                window: w.id.clone(),
                workspace: w.workspace.clone(),
            });
        if real_input {
            self.input_at = Some(started);
        }
        let mut result = self
            .dispatch_tool_inner(name, &args, windows.as_deref())
            .await;
        self.escalation = None;
        if real_input {
            self.input_at = Some(tokio::time::Instant::now());
        }
        if real_input
            && !self.in_screen_lease
            && let Ok(content) = result.as_mut()
            && self.status_at.get_or_insert(started).elapsed() > STATUS_REMIND_AFTER
        {
            self.status_at = Some(tokio::time::Instant::now());
            append_text(
                content,
                "(your on-screen status is over 2 minutes old: tell the user the current step with desktop_status)",
            );
        }
        if real_input && result.is_ok() {
            self.last_input_start = Some(started);
            if user_place.is_some() {
                self.user_window = user_place;
            }
        }
        if let (Some(note), Ok(content)) = (note, result.as_mut()) {
            append_text(content, &note);
        }
        if let Some(ho_note) = self
            .daemon
            .screen_requests
            .take_pending_handover_note(self.session_id)
            && let Ok(content) = result.as_mut()
        {
            append_text(content, &ho_note);
        }
        if !self.in_screen_lease {
            self.record_last_action_summary(name, &args);
        }
        let windows_after = self.daemon.backend.list_windows().await.ok();
        if let Some(ws) = &windows_after {
            remember_titles(&mut self.past_titles, ws);
            self.remember_first_seen(ws);
        }
        if real_input && result.is_ok() {
            // The key window may already have closed (Enter in a dialog): then `windows` has it.
            let lists = [windows_after.as_deref(), windows.as_deref()];
            self.remember_agent_window(lists.into_iter().flatten().flatten());
        }
        if !self.in_screen_lease {
            self.publish_handover_candidate(windows_after.as_deref().or(windows.as_deref()));
        }
        result
    }

    fn remember_agent_window<'a>(&mut self, mut windows: impl Iterator<Item = &'a WindowInfo>) {
        let Some(w) = windows.find(|w| self.key_window.as_deref() == Some(w.id.as_str())) else {
            return;
        };
        self.agent_windows.retain(|a| a.id != w.id);
        self.agent_windows.push(AgentWindow {
            id: w.id.clone(),
            pid: w.pid,
            workspace: w.workspace.clone(),
        });
    }

    fn remember_first_seen(&mut self, windows: &[WindowInfo]) {
        self.first_seen
            .retain(|id, _| windows.iter().any(|w| &w.id == id));
        let now = tokio::time::Instant::now();
        for w in windows {
            self.first_seen.entry(w.id.clone()).or_insert(now);
        }
    }

    /// Whether `now` is a window of the same app as `acted_on`, on the same workspace, that opened
    /// after this session's last input: the dialog that input opened, not the user stepping in.
    fn opened_by_last_input(&self, now: &WindowInfo, acted_on: &WindowInfo) -> bool {
        now.pid.is_some()
            && now.pid == acted_on.pid
            && now.workspace == acted_on.workspace
            && match (self.last_input_start, self.first_seen.get(&now.id)) {
                (Some(input), Some(seen)) => *seen >= input,
                _ => false,
            }
    }

    fn record_last_action_summary(&mut self, name: &str, args: &Value) {
        if matches!(
            name,
            "desktop_list_windows"
                | "desktop_cursor"
                | "desktop_review"
                | "desktop_status"
                | "desktop_wait"
                | "overlay_bubble"
                | "overlay_text"
                | "overlay_image"
                | "overlay_draw"
                | "overlay_clear"
        ) {
            return;
        }
        let summary = match name {
            "desktop_snapshot" => "snapshot".to_string(),
            "desktop_request_screen" => "request screen".to_string(),
            "desktop_batch" => {
                let n = args
                    .get("actions")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                match args.get("lanes").and_then(Value::as_array) {
                    Some(lanes) => format!("batch ({} lanes)", lanes.len()),
                    None => format!("batch ({n} steps)"),
                }
            }
            _ => journal::describe_ask(name, args, None),
        };
        let short: String = summary.chars().take(60).collect();
        self.last_action_summary = short;
    }

    fn publish_handover_candidate(&self, windows: Option<&[WindowInfo]>) {
        let Some(wid) = self.window_key.as_deref().filter(|k| *k != "all") else {
            self.daemon
                .screen_requests
                .remove_session_candidate(&self.daemon, self.session_id);
            return;
        };
        let allowed = self.daemon.allowed_workspaces();
        let win = windows.and_then(|ws| ws.iter().find(|w| w.id == wid));
        if windows.is_some() && win.is_none() {
            // The session's previously snapshotted window closed.
            self.daemon
                .screen_requests
                .remove_session_candidate(&self.daemon, self.session_id);
            return;
        }
        if let Some(w) = win
            && !allowed.is_empty()
            && !allowed.contains(&w.workspace)
        {
            self.daemon
                .screen_requests
                .remove_session_candidate(&self.daemon, self.session_id);
            return;
        }
        let window_label = match win {
            Some(w) if !w.title.is_empty() => {
                let title: String = w.title.chars().take(48).collect();
                format!("{} — {title}", w.class)
            }
            Some(w) => w.class.clone(),
            None => self.window_class.clone().unwrap_or_else(|| wid.to_string()),
        };
        self.daemon.screen_requests.update_session_candidate(
            &self.daemon,
            activity::HandoverCandidate {
                daemon_pid: std::process::id(),
                session_id: self.session_id,
                client: self.client_name.clone(),
                window_id: wid.to_string(),
                window_label,
                last_action: self.last_action_summary.clone(),
            },
        );
    }

    /// Enforce handover confinement for a concrete screen coordinate `(x, y)` before any real
    /// pointer action (`desktop_press`, `desktop_double_click`, `desktop_long_press`,
    /// `desktop_drag`, `desktop_scroll`, or element-click fallbacks in `desktop_focus` /
    /// `desktop_type`). Catches element centers that fall outside the handover window rect.
    async fn check_handover_point(
        &self,
        x: i32,
        y: i32,
        prefetched: Option<&[WindowInfo]>,
    ) -> Result<()> {
        if self.in_screen_lease {
            return Ok(());
        }
        let Some(ho) = self.daemon.screen_requests.active_handover() else {
            return Ok(());
        };
        if ho.session_id != self.session_id {
            bail!("{}", screen_request::HANDOVER_OTHER_SESSION_BLOCK);
        }
        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.daemon.backend.list_windows().await?;
                &owned
            }
        };
        let Some(ho_win) = windows.iter().find(|w| w.id == ho.window_id) else {
            bail!("Input blocked: handover window is no longer open");
        };
        let inside = ho_win.rect.contains(x, y)
            || windows
                .iter()
                .any(|w| ho.matches_window(w) && w.rect.contains(x, y));
        if !inside {
            let r = ho_win.rect;
            bail!(
                "Input blocked: point ({x}, {y}) is outside handover window `{}` (x {}..{}, y {}..{}); handover input is confined to that window",
                ho.window_class,
                r.x,
                r.x + r.width as i32,
                r.y,
                r.y + r.height as i32
            );
        }
        Ok(())
    }

    /// Enforce handover ownership, ended-handover notification, and window confinement on any
    /// real-input call (`!in_screen_lease`). Never skips `--confirm-before`.
    async fn check_handover_for_real_input(
        &mut self,
        name: &str,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        mut input: Option<&mut InputState>,
    ) -> Result<()> {
        if self.in_screen_lease {
            return Ok(());
        }
        self.daemon
            .screen_requests
            .expire_handover_if_due_with_input(&self.daemon, input.as_deref_mut())
            .await;
        if let Some(reason) = self
            .daemon
            .screen_requests
            .take_ended_handover_reason(self.session_id)
        {
            bail!(
                "Input blocked: handover ended ({reason}). Continue in the background or request the screen again."
            );
        }
        let Some(ho) = self.daemon.screen_requests.active_handover() else {
            return Ok(());
        };
        if ho.session_id != self.session_id {
            bail!("{}", screen_request::HANDOVER_OTHER_SESSION_BLOCK);
        }

        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.daemon.backend.list_windows().await?;
                &owned
            }
        };
        let Some(ho_win) = windows.iter().find(|w| w.id == ho.window_id) else {
            let _ = self
                .daemon
                .screen_requests
                .end_handover_with_input(&self.daemon, "window closed", None, false, input)
                .await;
            let _ = self
                .daemon
                .screen_requests
                .take_ended_handover_reason(self.session_id);
            bail!("Input blocked: handover ended (window closed)");
        };

        // Refuse explicit window targets outside the handover window.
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
                let matched = windows_matching(windows, spec);
                if matched.is_empty() || matched.iter().any(|w| !ho.matches_window(w)) {
                    bail!(
                        "Input blocked: during a handover, input is confined to `{}` ({}) — cannot target `{spec}`",
                        ho.window_class,
                        ho.window_id
                    );
                }
            }
        }

        // Refuse element IDs from another window's snapshot.
        for id_key in ["element_id", "from_id", "to_id"] {
            if let Some(el_id) = args.get(id_key).and_then(Value::as_str)
                && self.elements.get(el_id).is_some()
            {
                let ok_win = self.window_key.as_deref().is_some_and(|wk| {
                    wk == ho.window_id || windows.iter().any(|w| w.id == wk && ho.matches_window(w))
                });
                if !ok_win {
                    bail!(
                        "Input blocked: during a handover, `{id_key}` `{el_id}` belongs to another window (confined to `{}` ({}))",
                        ho.window_class,
                        ho.window_id
                    );
                }
            }
        }

        // Refuse raw coordinates outside the handover window (or its newly-opened dialogs).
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
            let (x, y) = self.resolve_target(args, id_key, x_key, y_key)?;
            let inside = ho_win.rect.contains(x, y)
                || windows
                    .iter()
                    .any(|w| ho.matches_window(w) && w.rect.contains(x, y));
            if !inside {
                let r = ho_win.rect;
                bail!(
                    "Input blocked: point ({x}, {y}) is outside handover window `{}` (x {}..{}, y {}..{}); handover input is confined to that window",
                    ho.window_class,
                    r.x,
                    r.x + r.width as i32,
                    r.y,
                    r.y + r.height as i32
                );
            }
        }

        // Refuse workspace switches and real input if focus left the handover window.
        if let Ok(Some(vis)) = self.daemon.backend.visible_workspaces().await
            && !vis.contains(&ho.window_workspace)
        {
            bail!(
                "Input blocked: workspace {} is no longer visible (handover is confined to `{}` on workspace {})",
                ho.window_workspace,
                ho.window_class,
                ho.window_workspace
            );
        }
        if name != "desktop_focus" {
            let focused = windows.iter().find(|w| w.focused);
            if !focused.is_some_and(|w| ho.matches_window(w)) {
                let other = focused.map_or("no window", |w| w.class.as_str());
                bail!(
                    "Input blocked: focus is on `{other}`, not handover window `{}` ({})",
                    ho.window_class,
                    ho.window_id
                );
            }
        }
        Ok(())
    }

    /// The window a background call acts on, as far as it can be told before the call runs.
    fn background_window<'w>(
        &self,
        args: &Value,
        windows: &'w [WindowInfo],
    ) -> Option<&'w WindowInfo> {
        let find = |spec: &str| {
            let id = pick_window(windows, Some(spec)).ok().flatten()?.id;
            windows.iter().find(|w| w.id == id)
        };
        let of_snapshot = || find(self.window_key.as_deref()?);
        let given = |v: Option<&'_ Value>| {
            v.and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        if args.get("element_id").is_some_and(|v| !v.is_null()) {
            return of_snapshot();
        }
        // The order in which `resolve_args_targets` looks for the target.
        let target = args.get("target").filter(|v| !v.is_null())?;
        given(target.get("window"))
            .or_else(|| {
                given(args.get("window_id").or_else(|| args.get("window"))).filter(|w| w != "all")
            })
            .map_or_else(
                || of_snapshot().or_else(|| windows.iter().find(|w| w.focused)),
                |spec| find(&spec),
            )
    }

    /// Wait until `name(args)` may run: background calls take turns with others on the same app,
    /// everything else runs alone. A background call whose window is unknown runs alone too.
    async fn acquire_input<'d>(
        &self,
        daemon: &'d SharedDaemon,
        name: &str,
        args: &Value,
        windows: Option<&[WindowInfo]>,
    ) -> InputAccess<'d> {
        let window = windows
            .filter(|_| is_background_call(name, args))
            .and_then(|ws| match name {
                "desktop_window" | "desktop_tab" => window::named_window(ws, args).ok(),
                "desktop_fill" => {
                    let id = fill::named_window(ws, args).ok()?.id;
                    ws.iter().find(|w| w.id == id)
                }
                _ => self.background_window(args, ws),
            });
        match window {
            Some(w) => InputAccess::background(daemon, w).await,
            None => InputAccess::exclusive(daemon).await,
        }
    }

    /// A call that started as a background action needs the input to itself. Others may have run
    /// while it waited, so its guards are checked again; the pending-request and handover guards
    /// follow in [`Self::focus_for_real_input`], before any real input.
    async fn switch_to_exclusive(&self, name: &str, input: &mut InputAccess<'_>) -> Result<()> {
        if !input.is_shared() {
            return Ok(());
        }
        if self.lane.is_some() {
            bail!("lanes are background only. No input was sent");
        }
        input.make_exclusive().await;
        self.daemon.require_writable(name).await?;
        self.check_target_window(None).await
    }

    /// A name target can turn out to be in another window than expected (the user moved on while
    /// the call waited): without that app's turn, run alone instead.
    async fn cover_resolved_window(&self, name: &str, input: &mut InputAccess<'_>) -> Result<()> {
        let Some(key) = self.window_key.as_deref() else {
            return Ok(());
        };
        if !input.is_shared() || input.has_turn_of_window(key) {
            return Ok(());
        }
        let windows = self.daemon.backend.list_windows().await.unwrap_or_default();
        if windows
            .iter()
            .any(|w| w.id == key && input.has_turn_of_app(&AppKey::of(w)))
        {
            return Ok(());
        }
        if self.lane.is_some() {
            bail!("the target is in another app than the lane's window. No input was sent");
        }
        self.switch_to_exclusive(name, input).await
    }

    async fn dispatch_tool_inner(
        &mut self,
        name: &str,
        args: &Value,
        windows: Option<&[WindowInfo]>,
    ) -> Result<Vec<Value>> {
        if self.daemon.vision_only() {
            let steps: Vec<&Value> = match args.get("actions").and_then(Value::as_array) {
                Some(a) if name == "desktop_batch" => a.iter().collect(),
                _ => vec![args],
            };
            for step in steps {
                let a = step.get("args").unwrap_or(step);
                for key in [
                    "element_id",
                    "target",
                    "from_id",
                    "to_id",
                    "from_target",
                    "to_target",
                ] {
                    if a.get(key).is_some_and(|v| !v.is_null()) {
                        bail!(
                            "vision-only mode: `{key}` is not available (there is no accessibility tree). Use x/y from the screenshot with coord_space:\"screenshot\". No input was sent"
                        );
                    }
                }
            }
        }
        let daemon = Arc::clone(&self.daemon);
        // Background actions share `input_lock` and take turns per app; all other mutating tools and
        // entire batches hold it alone. Read-only tools never acquire it, and lanes take it for
        // each step.
        let has_lanes = name == "desktop_batch" && lanes::requested(args);
        let mut input = if (is_mutating_call(name, args) || name == "desktop_batch") && !has_lanes {
            self.acquire_input(&daemon, name, args, windows).await
        } else {
            InputAccess::none(&daemon)
        };

        // Pre-flight mutating gates BEFORE publishing `Controlling` activity so blocked calls
        // (`--read-only`, panic `STOP`, session lock, pending screen request, `--allow-workspace`)
        // never flash the border orange.
        if is_mutating_call(name, args) {
            self.daemon.require_writable(name).await?;
            if !self.in_screen_lease && !is_background_call(name, args) {
                self.daemon.check_no_pending_screen_request()?;
                self.check_handover_for_real_input(name, args, None, input.state_opt())
                    .await?;
            }
        }

        let allowed = self.daemon.allowed_workspaces();
        // Fetch open windows at most ONCE per tool call when needed for activity label,
        // workspace guard, `desktop_list_windows`, `desktop_snapshot`, `desktop_ocr`, `desktop_type`,
        // or `desktop_request_screen`.
        let need_windows = self.daemon.activity.publishing()
            || !allowed.is_empty()
            || matches!(
                name,
                "desktop_list_windows"
                    | "desktop_snapshot"
                    | "desktop_ocr"
                    | "desktop_type"
                    | "desktop_request_screen"
            );
        let prefetched_windows = if need_windows {
            self.daemon.backend.list_windows().await.ok()
        } else {
            None
        };

        if is_mutating_call(name, args) && !allowed.is_empty() {
            self.daemon
                .check_workspace_with(name, args, prefetched_windows.as_deref())
                .await?;
            if is_background_call(name, args) {
                self.preflight_background_workspace(name, args, prefetched_windows.as_deref())
                    .await?;
            }
        }

        // For `desktop_batch` with mutating steps, defer publishing `Controlling` until a mutating
        // step actually passes its guards inside `tool_batch`, so blocked batches (`--read-only`,
        // panic `STOP`, session lock, `--allow-workspace`) never flash the border orange.
        let batch_controlling = name == "desktop_batch"
            && activity::classify_tool(name, args) == Some(activity::Activity::Controlling);
        let _activity_guard = match activity::classify_tool(name, args) {
            // Each lane publishes its own.
            Some(kind) if !batch_controlling && !has_lanes => {
                let kind = if self.daemon.activity.publishing() {
                    self.overlay_activity(name, args, kind, prefetched_windows.as_deref())
                        .await
                } else {
                    kind
                };
                let target = self.activity_target_label(name, args, prefetched_windows.as_deref());
                self.track_status(name, args, kind);
                Some(
                    self.daemon
                        .activity
                        .begin_for(kind, &target, &self.client_name),
                )
            }
            _ => None,
        };

        self.dispatch_inner(name, args, prefetched_windows, &mut input)
            .await
    }

    /// Keep the on-screen status line in step with what this session is doing.
    fn track_status(&self, name: &str, args: &Value, kind: activity::Activity) {
        if !self.in_screen_lease
            && let Some(words) = status_words(name, args)
        {
            self.daemon
                .activity
                .track_action(self.session_id, &words, kind);
        }
    }

    /// `desktop_status`: the agent's own words on screen, or "finished" (which also ends its
    /// handover and gives the user back the window they were in). Sends no input.
    async fn tool_status(&mut self, args: &Value) -> Result<Vec<Value>> {
        let note = args.get("note").and_then(Value::as_str).unwrap_or("");
        let done = args.get("done").and_then(Value::as_bool).unwrap_or(false);
        if !done && note.trim().is_empty() {
            bail!("Pass `note` (what you are doing, a few words) or `done`: true");
        }
        self.status_at = (!done).then(tokio::time::Instant::now);
        if !done {
            self.daemon
                .activity
                .set_status(self.session_id, note, false);
            return Ok(text_content("Status shown to the user".to_string()));
        }
        if let Some(w) = self.unanswered_window().await {
            bail!(
                "Not marked as finished: `{}` ({}) opened after your last action and may be waiting for an answer. Look at it (desktop_snapshot window_id \"{}\"), then call this again",
                w.class,
                w.title.chars().take(60).collect::<String>(),
                w.id
            );
        }
        let keep = args.get("stay").and_then(Value::as_bool).unwrap_or(false);
        let handover = self
            .daemon
            .screen_requests
            .active_handover()
            .filter(|h| h.session_id == self.session_id);
        let place = self.user_window.take();
        let mut text = "Finished: shown to the user".to_string();
        if let Some(ho) = handover {
            self.daemon
                .screen_requests
                .end_handover(
                    &self.daemon,
                    "agent finished",
                    Some((self.session_id, &ho.request_id)),
                    false,
                )
                .await?;
            // The agent ended it itself: its next call needs no "handover ended" refusal.
            let _ = self
                .daemon
                .screen_requests
                .take_ended_handover_reason(self.session_id);
            text.push_str("; handover ended and their screen restored");
        } else if !keep
            && let Some(place) = place
            && self.return_user_to(&place).await
        {
            text.push_str("; their previous window has focus again");
        }
        self.agent_windows.clear();
        self.daemon.activity.set_status(self.session_id, note, true);
        Ok(text_content(text))
    }

    /// A window on the agent's workspace that opened after its last input and is still open (an
    /// options dialog after "Export"). Reported once per window: the agent may well want it there.
    async fn unanswered_window(&mut self) -> Option<WindowInfo> {
        let input = self.last_input_start?;
        // Slow apps open the next dialog a second or two after the click.
        let settle = Duration::from_millis(1500).saturating_sub(input.elapsed());
        tokio::time::sleep(settle).await;
        let windows = self.daemon.backend.list_windows().await.ok()?;
        self.remember_first_seen(&windows);
        let workspace = windows
            .iter()
            .find(|w| self.key_window.as_deref() == Some(w.id.as_str()))
            .or_else(|| windows.iter().find(|w| w.focused))?
            .workspace
            .clone();
        let new = windows.into_iter().find(|w| {
            w.workspace == workspace
                && self.first_seen.get(&w.id).is_some_and(|t| *t >= input)
                && !self.reported_windows.contains(&w.id)
        })?;
        self.reported_windows.insert(new.id.clone());
        Some(new)
    }

    /// Focus the window the user was in, unless they already moved on by themselves.
    async fn return_user_to(&mut self, place: &UserPlace) -> bool {
        if self.daemon.require_writable("desktop_focus").await.is_err() {
            return false;
        }
        let Ok(windows) = self.daemon.backend.list_windows().await else {
            return false;
        };
        let focused = windows.iter().find(|w| w.focused);
        let visible = match focused {
            Some(_) => None,
            None => self
                .daemon
                .backend
                .visible_workspaces()
                .await
                .ok()
                .flatten(),
        };
        let agent_in_front = self.agent_in_front(&windows, visible.as_deref());
        let still_there = windows
            .iter()
            .any(|w| w.id == place.window && w.workspace == place.workspace);
        if !agent_in_front || focused.is_some_and(|f| f.id == place.window) || !still_there {
            return false;
        }
        let ok = self
            .daemon
            .backend
            .focus_window(&place.window)
            .await
            .is_ok();
        if ok {
            self.key_window = None;
        }
        ok
    }

    /// Whether the user is still looking at the agent's work rather than at a window they chose.
    /// When the agent's last window closed (a dialog it answered, an app it quit), focus falls to
    /// another of its windows, or to nothing on a workspace that is now empty.
    fn agent_in_front(&self, windows: &[WindowInfo], visible: Option<&[String]>) -> bool {
        let last = windows
            .iter()
            .find(|w| self.key_window.as_deref() == Some(w.id.as_str()));
        match (windows.iter().find(|w| w.focused), last) {
            (Some(f), Some(w)) => f.id == w.id || self.opened_by_last_input(f, w),
            (Some(f), None) => self.agent_windows.iter().any(|a| {
                a.id == f.id || (a.pid.is_some() && a.pid == f.pid && a.workspace == f.workspace)
            }),
            (None, None) => self.agent_windows.last().is_some_and(|a| {
                visible.is_some_and(|v| v.contains(&a.workspace))
                    && !windows.iter().any(|w| w.workspace == a.workspace)
            }),
            (None, Some(_)) => false,
        }
    }

    /// Resolve the human-readable activity target label (window class) for `status` / overlay.
    /// For `pointer:false` background calls, attribute the background target window rather than
    /// whatever unrelated window happens to hold compositor focus.
    fn activity_target_label(
        &self,
        name: &str,
        args: &Value,
        prefetched_windows: Option<&[WindowInfo]>,
    ) -> String {
        if !self.daemon.activity.publishing() {
            return String::new();
        }
        let spec = args.get("window_id").and_then(Value::as_str).or_else(|| {
            if is_background_call(name, args) {
                args.pointer("/target/window")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| self.window_key.as_deref().filter(|k| *k != "all"))
            } else {
                None
            }
        });
        match prefetched_windows {
            Some(ws) => target_label(ws, spec),
            None => spec.unwrap_or_default().to_string(),
        }
    }

    /// Pre-flight `--allow-workspace` for a `pointer:false` call BEFORE publishing `Controlling`
    /// activity so blocked background calls never flash the border orange.
    async fn preflight_background_workspace(
        &self,
        name: &str,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
    ) -> Result<()> {
        let allowed = self.daemon.allowed_workspaces();
        if allowed.is_empty() {
            return Ok(());
        }
        if matches!(name, "desktop_fill" | "desktop_tab") {
            let owned;
            let windows = match prefetched {
                Some(ws) => ws,
                None => {
                    owned = self.daemon.backend.list_windows().await?;
                    &owned
                }
            };
            let id = fill::named_window(windows, args)?.id;
            if let Some(reason) = target_window_block_reason(&allowed, windows, Some(&id)) {
                bail!("{reason}");
            }
            return Ok(());
        }
        if let Some(el_id) = args.get("element_id").and_then(Value::as_str) {
            if self.elements.get(el_id).is_none() {
                // Let `element_for` report the canonical `Unknown element:` error.
                return Ok(());
            }
            return self.check_target_window(prefetched).await;
        }
        if let Some(explicit_win) = args
            .pointer("/target/window")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let owned;
            let windows = match prefetched {
                Some(ws) => ws,
                None => {
                    owned = self.daemon.backend.list_windows().await?;
                    &owned
                }
            };
            let resolved_id = pick_window(windows, Some(explicit_win))
                .ok()
                .flatten()
                .map(|w| w.id);
            if let Some(reason) =
                target_window_block_reason(&allowed, windows, resolved_id.as_deref())
            {
                bail!("{reason}");
            }
            return Ok(());
        }
        if args.get("target").is_some_and(|v| !v.is_null()) && self.window_key.is_some() {
            return self.check_target_window(prefetched).await;
        }
        Ok(())
    }

    async fn dispatch_inner(
        &mut self,
        name: &str,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        if name == "desktop_batch" {
            return self.tool_batch(args, input).await;
        }
        self.recent_paste_settled = false;
        self.recent_action_settled_ms = 0;
        self.recent_action_event_settled = false;
        let bg_call = is_background_call(name, args);
        // `desktop_window` replies with the new rectangle: nothing else to look at.
        // Nor `desktop_tab`, which replies with what changed in the page.
        let observable = (is_mutating_tool(name)
            && !matches!(name, "desktop_window" | "desktop_tab"))
            || name == "desktop_wait_for";
        let (obs_mode, settle_mode) = if observable {
            (parse_observe_mode(args)?, parse_settle_mode(args)?)
        } else {
            ("none", SettleMode::Fixed)
        };
        let auto_watch = if observable
            && obs_mode != "none"
            && settle_mode == SettleMode::Auto
            && !(bg_call && args.get("action_settle_ms").is_none())
        {
            self.start_settle_watch(args).await
        } else {
            None
        };
        let mut content = self
            .exec_tool(name, args, prefetched_windows, input, None)
            .await?;
        if observable && obs_mode != "none" {
            match settle_mode {
                SettleMode::Auto => {
                    let (settled_ms, sleep_ms) = if self.recent_action_event_settled {
                        (self.recent_action_settled_ms, 0)
                    } else if let Some(mut w) = auto_watch {
                        let mut cap = if name == "desktop_wait_for" {
                            args.get("settle_ms")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                .min(5000)
                        } else {
                            auto_settle_cap_ms(args)
                        };
                        if self.recent_paste_settled {
                            cap = if args.get("settle_ms").is_none() {
                                0
                            } else {
                                cap.saturating_sub(150)
                            };
                        }
                        let out = w
                            .settle_quiet(
                                a11y_events::AUTO_QUIET,
                                a11y_events::AUTO_INITIAL_WAIT,
                                Duration::from_millis(cap),
                            )
                            .await;
                        (out.waited.as_millis() as u64, 0)
                    } else {
                        // Fallback to fixed settle when events are unavailable (`eventSettle: false`).
                        let mut wait_ms = if name == "desktop_wait_for" {
                            args.get("settle_ms")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                .min(5000)
                        } else {
                            settle_ms(args)
                        };
                        if self.recent_paste_settled {
                            wait_ms = wait_ms.saturating_sub(150);
                        }
                        if self.recent_action_settled_ms > 0 {
                            wait_ms = wait_ms.saturating_sub(self.recent_action_settled_ms);
                        }
                        (wait_ms, wait_ms)
                    };
                    let extra = match self.observe(obs_mode, sleep_ms, bg_call).await {
                        Ok(text) => format!("settled_ms={settled_ms}\n{text}"),
                        Err(err) => format!("settled_ms={settled_ms}\nobserve failed: {err:#}"),
                    };
                    append_text(&mut content, &extra);
                }
                SettleMode::Fixed => {
                    // wait_for already waited for its condition: no default settle.
                    let mut wait_ms = if name == "desktop_wait_for" {
                        args.get("settle_ms")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .min(5000)
                    } else {
                        settle_ms(args)
                    };
                    // Clipboard paste+restore already slept 150 ms; avoid stacking another 150 ms.
                    if self.recent_paste_settled {
                        wait_ms = wait_ms.saturating_sub(150);
                    }
                    // `pointer:false` already waited `action_settle_ms`; avoid stacking `settle_ms`.
                    if self.recent_action_settled_ms > 0 {
                        wait_ms = wait_ms.saturating_sub(self.recent_action_settled_ms);
                    }
                    let extra = match self.observe(obs_mode, wait_ms, bg_call).await {
                        Ok(text) => text,
                        Err(err) => format!("observe failed: {err:#}"),
                    };
                    append_text(&mut content, &extra);
                }
            }
        }
        Ok(content)
    }

    /// Run one tool without any post-action observation. When called from `desktop_batch`,
    /// `batch_activity` is populated lazily right after the first mutating action passes all
    /// guards, so blocked batches never flash the border orange.
    async fn exec_tool(
        &mut self,
        name: &str,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
        input: &mut InputAccess<'_>,
        batch_activity: Option<&mut Option<activity::ActivityGuard>>,
    ) -> Result<Vec<Value>> {
        // Whether it is input depends on its arguments: it applies the guards itself.
        if name == "desktop_terminal" {
            return self.tool_terminal(args, input, batch_activity).await;
        }
        if is_mutating_call(name, args) {
            self.daemon.require_writable(name).await?;
            // Before anything uses an element's position: its window may have moved since.
            if self.lane.is_none()
                && args.get("pointer").and_then(Value::as_bool) != Some(false)
                && ["element_id", "from_id", "to_id"]
                    .iter()
                    .any(|k| args.get(*k).is_some_and(|v| !v.is_null()))
            {
                self.follow_window(prefetched_windows.as_deref()).await?;
            }
            if !self.in_screen_lease && !is_background_call(name, args) {
                self.daemon.check_no_pending_screen_request()?;
                self.check_handover_for_real_input(
                    name,
                    args,
                    prefetched_windows.as_deref(),
                    input.state_opt(),
                )
                .await?;
            }
            // Steps of an approved screen lease were shown to the user and allowed: not gated.
            // During a handover `in_screen_lease` stays false so `--confirm-before` STILL applies!
            if !self.in_screen_lease {
                self.check_confirm_gate(name, args, input.state_opt())
                    .await?;
            }
            self.check_shown_id(args)?;
            if !self.daemon.allowed_workspaces().is_empty() {
                self.daemon
                    .check_workspace_with(name, args, prefetched_windows.as_deref())
                    .await?;
                if is_background_call(name, args) {
                    self.preflight_background_workspace(name, args, prefetched_windows.as_deref())
                        .await?;
                }
            }
            if let Some(slot) = batch_activity {
                let owned;
                let ws = match prefetched_windows.as_deref() {
                    Some(w) => Some(w),
                    None if self.daemon.activity.publishing() => {
                        owned = self.daemon.backend.list_windows().await.ok();
                        owned.as_deref()
                    }
                    None => None,
                };
                let kind = self
                    .overlay_activity(name, args, activity::Activity::Controlling, ws)
                    .await;
                // The first mutating step publishes; a later real-input step after background
                // ones raises it to controlling (the tracker never lowers a state).
                if slot.is_none() || kind == activity::Activity::Controlling {
                    let label = self.activity_target_label(name, args, ws);
                    self.track_status("desktop_batch", args, kind);
                    *slot = Some(
                        self.daemon
                            .activity
                            .begin_for(kind, &label, &self.client_name),
                    );
                }
            }
        }
        // Its `target` is in the page, not in the accessibility tree.
        if name == "desktop_tab" {
            return self
                .exec_resolved(name, args, prefetched_windows, input)
                .await;
        }
        if let Some((resolved, notes)) = self.resolve_args_targets(name, args).await? {
            // Re-run handover confinement and `--confirm-before` on the resolved element IDs:
            // role/near-only targets (without a `name`) or targets resolved in a fresh walk only
            // reveal their element name and window after resolution.
            if is_mutating_tool(name) && !self.in_screen_lease {
                if !is_background_call(name, &resolved) {
                    self.check_handover_for_real_input(name, &resolved, None, input.state_opt())
                        .await?;
                }
                self.check_confirm_gate(name, &resolved, input.state_opt())
                    .await?;
            }
            if is_mutating_tool(name) {
                self.cover_resolved_window(name, input).await?;
            }
            // Name targets walked fresh: window lists fetched earlier may be stale.
            let mut content = self.exec_resolved(name, &resolved, None, input).await?;
            Self::apply_target_notes(&mut content, &notes);
            return Ok(content);
        }
        self.exec_resolved(name, args, prefetched_windows, input)
            .await
    }

    async fn exec_resolved(
        &mut self,
        name: &str,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        let started = tokio::time::Instant::now();
        let journal_ctx = if is_mutating_call(name, args) {
            Some(self.journal_begin(name, args).await)
        } else {
            None
        };
        let result = self
            .exec_resolved_journaled(name, args, prefetched_windows, input)
            .await;
        self.outdate_last_read(name);
        let mut result = result;
        if let Some(ctx) = journal_ctx {
            self.journal_end(started, ctx, &result);
            if let Ok(content) = result.as_mut()
                && self.journal.take_hint()
            {
                append_text(content, journal::REVIEW_HINT);
            }
        }
        result
    }

    /// Record what an input action is about to do (see [`journal`]).
    async fn journal_begin(&mut self, name: &str, args: &Value) -> journal::Entry {
        let target = args
            .get("element_id")
            .and_then(Value::as_str)
            .and_then(|id| self.elements.get(id))
            .map(|el| journal::Target {
                role: el.role.clone(),
                name: el.match_name().to_string(),
                bus: el.bus.clone(),
                path: el.path.clone(),
            });
        let before = match &target {
            Some(t) if !t.bus.is_empty() && !cfg!(test) => match self.daemon.ensure_a11y().await {
                Ok(a11y) => a11y.element_brief(&t.bus, &t.path).await,
                Err(_) => None,
            },
            _ => None,
        };
        let windows = self
            .daemon
            .backend
            .list_windows()
            .await
            .ok()
            .map(|ws| ws.iter().map(journal::Win::from_info).collect());
        self.journal_baseline();
        journal::Entry {
            seq: 0,
            tool: name.to_string(),
            ask: journal::describe_ask(name, args, target.as_ref()),
            target,
            outcome: Ok(String::new()),
            before,
            windows,
            details: Vec::new(),
        }
    }

    /// Remember what the session window holds before the first action of a review period.
    fn journal_baseline(&mut self) {
        if self.journal.baseline.is_none()
            && self.lane.is_none()
            && let Some(key) = self.window_key.clone().filter(|k| k != "all")
            && !self.elements.is_empty()
        {
            self.journal.baseline = Some(journal::Baseline {
                window: key,
                first_seq: self.journal.upcoming_seq(),
                keys: self
                    .elements
                    .elements()
                    .iter()
                    .map(|e| (e.bus.clone(), e.path.clone()))
                    .collect(),
            });
        }
    }

    fn journal_end(
        &mut self,
        started: tokio::time::Instant,
        mut entry: journal::Entry,
        result: &Result<Vec<Value>>,
    ) {
        entry.outcome = match result {
            Ok(content) => Ok(content
                .first()
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .and_then(|t| t.lines().next())
                .unwrap_or("")
                .to_string()),
            Err(e) => Err(format!("{e:#}")),
        };
        // A lane's actions go to the journal of the session that sent them, in order.
        if let Some(lane) = &mut self.lane {
            lane.actions.push((started, entry));
            return;
        }
        entry.seq = self.journal.next_seq();
        self.journal.push(entry);
    }

    /// `desktop_review`: the journal since the last review, with each target's state now.
    async fn tool_review(&mut self, args: &Value) -> Result<Vec<Value>> {
        for snap in self
            .daemon
            .screen_requests
            .take_unreviewed_terminal(self.session_id)
        {
            let mut entry = journal::entry_from_screen_request(&snap);
            entry.seq = self.journal.next_seq();
            self.journal.push(entry);
        }
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let (entries, skipped) = self.journal.take_for_review(all);
        let a11y = if cfg!(test) {
            None
        } else {
            self.daemon.ensure_a11y().await.ok()
        };
        let mut cache: HashMap<(String, String), Option<crate::a11y::ElemBrief>> = HashMap::new();
        let mut now_states = Vec::with_capacity(entries.len());
        for e in &entries {
            let now = match (&e.target, &a11y) {
                (Some(t), Some(a)) if !t.bus.is_empty() => {
                    let key = (t.bus.clone(), t.path.clone());
                    if let Some(v) = cache.get(&key) {
                        Some(v.clone())
                    } else {
                        let v = a.element_brief(&t.bus, &t.path).await;
                        cache.insert(key, v.clone());
                        Some(v)
                    }
                }
                _ => None,
            };
            now_states.push(now);
        }
        let current: Option<Vec<journal::Win>> = self
            .daemon
            .backend
            .list_windows()
            .await
            .ok()
            .map(|ws| ws.iter().map(journal::Win::from_info).collect());
        // What appeared inside the session window since the first reviewed action.
        let mut appeared = None;
        if let Some(base) = self.journal.baseline.take()
            && let (Some(a), Ok(ws)) = (&a11y, self.daemon.backend.list_windows().await)
            && let Some(win) = ws.iter().find(|w| w.id == base.window)
            && let Ok(snap) = a
                .snapshot_window_in(Some(win), &ws, 500, crate::a11y::DEFAULT_MAX_DEPTH)
                .await
        {
            let new: Vec<(String, String)> = snap
                .elements
                .elements()
                .iter()
                .filter(|e| !base.keys.contains(&(e.bus.clone(), e.path.clone())))
                .map(|e| (e.role.clone(), e.match_name().to_string()))
                .collect();
            appeared = journal::appeared_line(&format!("`{}`", win.class), base.first_seq, &new);
        }
        let text = journal::render(
            &entries,
            skipped,
            &now_states,
            current.as_deref(),
            appeared.as_deref(),
        );
        Ok(vec![json!({ "type": "text", "text": text })])
    }

    /// Extract a bare URL from an address-bar-like element in `self.elements`, if any (used only
    /// to extract the hostname/domain for browser profile keys; full URLs are never stored).
    fn browser_url_hint(&self) -> Option<&str> {
        self.elements.elements().iter().find_map(|e| {
            if matches!(
                e.role.as_str(),
                "entry" | "text" | "combo box" | "autocomplete"
            ) {
                let v = e.value.as_deref()?;
                if v.starts_with("http://") || v.starts_with("https://") {
                    return Some(v);
                }
            }
            None
        })
    }

    /// Profile key (`<class>` or `<class>#<salted-domain-hash>` for browsers) for `win`.
    fn profile_key_for_window(&self, win: Option<&WindowInfo>) -> Option<String> {
        let class = win.map(|w| w.class.as_str())?;
        let url = profiles::is_browser_class(class)
            .then(|| self.browser_url_hint())
            .flatten();
        self.daemon.profiles.key_for(class, url)
    }

    /// Profile key for the session's active/snapshotted window from `windows` (or cached class).
    fn profile_key_from_windows(&self, windows: Option<&[WindowInfo]>) -> Option<String> {
        if let Some(ws) = windows {
            let win = self
                .window_key
                .as_deref()
                .filter(|k| *k != "all")
                .and_then(|k| ws.iter().find(|w| w.id == k))
                .or_else(|| ws.iter().find(|w| w.focused));
            if let Some(k) = self.profile_key_for_window(win) {
                return Some(k);
            }
        }
        let class = self.window_class.as_deref()?;
        let url = profiles::is_browser_class(class)
            .then(|| self.browser_url_hint())
            .flatten();
        self.daemon.profiles.key_for(class, url)
    }

    async fn exec_resolved_journaled(
        &mut self,
        name: &str,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        let background = is_background_call(name, args) && name != "desktop_window";
        // Apps whose window is in the background may open popups/dialogs as new windows on the
        // user's visible workspace; remember the windows so those can be moved back afterwards.
        let bg_window = if name == "desktop_tab" {
            // It never becomes the session's window: its elements are not the snapshot's.
            let windows = match &prefetched_windows {
                _ if !is_mutating_call(name, args) => None,
                Some(ws) => Some(ws.clone()),
                None => self.daemon.backend.list_windows().await.ok(),
            };
            windows.and_then(|ws| window::named_window(&ws, args).ok().map(|w| w.id.clone()))
        } else {
            background
                .then(|| self.window_key.clone())
                .flatten()
                .filter(|k| k != "all")
        };
        let mut windows_before = match (&bg_window, prefetched_windows.as_ref()) {
            (Some(_), Some(ws)) => Some(ws.clone()),
            (Some(_), None) => self.daemon.backend.list_windows().await.ok(),
            (None, _) => None,
        };
        let profile_key = self
            .profile_key_from_windows(windows_before.as_deref().or(prefetched_windows.as_deref()));
        let learned_silent = profile_key
            .as_deref()
            .is_some_and(|k| self.daemon.profiles.sends_no_atspi_events(k));
        let learned_wrong_ws_popups = profile_key
            .as_deref()
            .is_some_and(|k| self.daemon.profiles.popups_wrong_workspace(k));

        let daemon = Arc::clone(&self.daemon);
        let running = match (&bg_window, windows_before.as_mut()) {
            (Some(key), Some(before)) => Some(daemon.background_actions.begin(key, before)),
            _ => None,
        };

        // 0.3 background settle: always subscribe to the target app's AT-SPI events from before
        // the action (unless explicit `action_settle_ms` was passed). Even when the app has been
        // learned as silent (3 consecutive silent actions), we still subscribe with the short cap
        // so any reaction resets the streak.
        let mut watch = None;
        #[cfg(test)]
        let mut fake_bg_rx: Option<tokio::sync::mpsc::Receiver<()>> = None;
        // `desktop_fill` reads its writes back and settles on its own submit.
        let self_settled = matches!(name, "desktop_fill" | "desktop_tab");
        if background && !self_settled && args.get("action_settle_ms").is_none() {
            #[cfg(test)]
            {
                fake_bg_rx = self.daemon.pop_fake_bg_event_rx();
            }
            let bus = args
                .get("element_id")
                .and_then(Value::as_str)
                .and_then(|id| self.elements.get(id))
                .map(|el| el.bus.clone())
                .filter(|b| !b.is_empty());
            #[cfg(test)]
            let skip_real_watch =
                fake_bg_rx.is_some() || self.daemon.fake_atspi.lock().unwrap().is_some();
            #[cfg(not(test))]
            let skip_real_watch = false;
            if !skip_real_watch
                && let Some(bus) = bus
                && let Ok(a11y) = self.daemon.ensure_a11y().await
            {
                watch = a11y.watch_app_events(&bus).await;
            }
        }
        let mut result = self
            .exec_resolved_inner(name, args, prefetched_windows, input)
            .await;
        if let Some(ws) = input.windows_at_switch.take() {
            windows_before = Some(ws);
        }
        if background && let Ok(content) = result.as_mut() {
            // Still this app's turn, and no real input: nothing else can race the app.
            let max_wait = if learned_silent {
                Duration::from_millis(profiles::SHORT_SILENT_SETTLE_MS)
            } else {
                a11y_events::MAX_WAIT
            };
            let settled_out = {
                #[cfg(test)]
                if let Some(mut rx) = fake_bg_rx {
                    Some(a11y_events::settle(&mut rx, a11y_events::QUIET, max_wait).await)
                } else if let Some(mut w) = watch {
                    Some(w.settle(a11y_events::QUIET, max_wait).await)
                } else {
                    None
                }
                #[cfg(not(test))]
                if let Some(mut w) = watch {
                    Some(w.settle(a11y_events::QUIET, max_wait).await)
                } else {
                    None
                }
            };
            if self_settled {
                self.recent_action_event_settled = true;
            } else if let Some(out) = settled_out {
                self.recent_action_settled_ms = out.waited.as_millis() as u64;
                self.recent_action_event_settled = true;
                if let Some(ref key) = profile_key {
                    self.daemon
                        .profiles
                        .record_atspi_event_result(key, out.reacted());
                }
                if !out.reacted() {
                    append_text(
                        content,
                        &format!(
                            "(settle: the app sent no accessibility events within {} ms. Some apps (Firefox on a hidden workspace, Qt menus) never send them, and the action may still be taking effect: check with a snapshot, `expect` or desktop_wait_for before retrying, since a retry may repeat the action)",
                            max_wait.as_millis()
                        ),
                    );
                }
            } else {
                let ms = background_settle_ms(args);
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    self.recent_action_settled_ms = ms;
                }
            }
            if let (Some(key), Some(before)) = (bg_window, windows_before) {
                let mut rehomed = self.rehome_new_windows(&key, &before).await;
                if rehomed.is_none() && learned_wrong_ws_popups {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    rehomed = self.rehome_new_windows(&key, &before).await;
                }
                if let Some(note) = rehomed {
                    if let Some(ref pkey) = profile_key {
                        self.daemon
                            .profiles
                            .record_popups_wrong_workspace(pkey, true);
                    }
                    append_text(content, &note);
                }
                // A background action must not take the user's screen: an app that grabbed
                // focus (Qt opens combo popups as new windows, which the compositor focuses,
                // switching workspace) gives it back to the window the user had. Shared access is
                // enough: it keeps real input out, and waiting for the other background actions
                // would leave the user typing into the wrong window.
                let _checking = daemon.focus_back.lock().await;
                if let Ok(after) = self.daemon.backend.list_windows().await
                    && let Some(prev) = focus_to_restore(&key, &before, &after)
                    && let Some(now) = after.iter().find(|w| w.focused)
                    && !running.as_ref().is_some_and(|r| r.is_anothers(now))
                    && !self.daemon.screen_requests.handover_took_focus(now, prev)
                    && self.daemon.backend.focus_window(&prev.id).await.is_ok()
                {
                    append_text(
                        content,
                        &format!(
                            "(the app took focus during the background action; gave it back to `{}`)",
                            prev.class
                        ),
                    );
                }
                drop(running);
            }
        }
        result
    }

    /// Move windows that appeared during a background action, belong to the target window's
    /// process and landed on another workspace, to the target's workspace. Returns a note.
    async fn rehome_new_windows(&self, target_id: &str, before: &[WindowInfo]) -> Option<String> {
        let after = self.daemon.backend.list_windows().await.ok()?;
        let moves = windows_to_rehome(target_id, before, &after);
        let target_ws = after.iter().find(|w| w.id == target_id)?.workspace.clone();
        let mut moved = Vec::new();
        for w in moves {
            if matches!(
                self.daemon
                    .backend
                    .move_window_to_workspace(&w.id, &target_ws)
                    .await,
                Ok(true)
            ) {
                moved.push(format!("{} from workspace {}", w.class, w.workspace));
            }
        }
        (!moved.is_empty()).then(|| {
            format!(
                "(moved {} window(s) the app opened elsewhere to workspace {target_ws}: {})",
                moved.len(),
                moved.join(", ")
            )
        })
    }

    async fn exec_resolved_inner(
        &mut self,
        name: &str,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        if name != "desktop_batch"
            && self.daemon.on_virtual_screen()
            && let Some(why) =
                virtual_screen_refusal(name, args, !self.daemon.confirm_before().is_empty())
        {
            bail!(why);
        }
        match name {
            "desktop_launch" => self.tool_launch(args).await,
            "desktop_wait_for" => self.tool_wait_for(args).await,
            "desktop_window" => self.tool_window(args).await,
            "desktop_list_windows" => self.tool_list_windows(prefetched_windows).await,
            "desktop_snapshot" => self.tool_snapshot(args, prefetched_windows).await,
            "desktop_zoom" => self.tool_zoom(args).await,
            "desktop_ocr" => self.tool_ocr(args, prefetched_windows).await,
            "desktop_get_text" => self.tool_get_text(args).await,
            "desktop_review" => self.tool_review(args).await,
            "desktop_status" => self.tool_status(args).await,
            "desktop_wait" => self.tool_wait(args).await,
            "desktop_cursor" => self.tool_cursor().await,
            "desktop_request_screen" => {
                self.tool_request_screen(args, prefetched_windows.as_deref())
                    .await
            }
            "overlay_bubble" => self.tool_overlay_bubble(args).await,
            "overlay_text" => self.tool_overlay_text(args).await,
            "overlay_image" => self.tool_overlay_image(args).await,
            "overlay_draw" => self.tool_overlay_draw(args).await,
            "overlay_clear" => self.tool_overlay_clear(args).await,
            "desktop_focus" => {
                self.tool_focus(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_press" => {
                self.tool_press(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_double_click" => {
                let input = input.state()?;
                self.tool_double_click(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_long_press" => {
                let input = input.state()?;
                self.tool_long_press(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_drag" => {
                let input = input.state()?;
                self.tool_drag(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_scroll" => {
                let input = input.state()?;
                self.tool_scroll(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_type" => {
                self.tool_type(args, prefetched_windows.as_deref(), input)
                    .await
            }
            "desktop_hotkey" => {
                let input = input.state()?;
                self.tool_hotkey(args, input).await
            }
            "desktop_fill" => self.tool_fill(args, input).await,
            "desktop_tab" => self.tool_tab(args).await,
            "desktop_batch" => bail!("desktop_batch cannot be nested"),
            other => bail!("Unknown tool: `{other}`"),
        }
    }

    /// Best-effort AT-SPI bus for the window currently acted on (element's bus, else first
    /// element in this session's snapshot).
    fn target_bus_for_settle(&self, args: &Value) -> Option<String> {
        args.get("element_id")
            .and_then(Value::as_str)
            .and_then(|id| self.elements.get(id))
            .map(|el| el.bus.clone())
            .filter(|b| !b.is_empty())
            .or_else(|| {
                self.elements
                    .elements()
                    .iter()
                    .find(|e| !e.bus.is_empty())
                    .map(|e| e.bus.clone())
            })
    }

    /// Start a combined AT-SPI change + shared compositor window-event watch for `settle: "auto"`.
    /// Reuses WP2's [`events::EventBroker`] window stream instead of opening a duplicate compositor
    /// socket. Returns `None` when events are unavailable (`eventSettle: false`), causing fallback
    /// to fixed settle.
    async fn start_settle_watch(&self, args: &Value) -> Option<a11y_events::SettleWatch> {
        #[cfg(test)]
        if let Some(rx) = self.daemon.take_fake_settle_rx() {
            return Some(a11y_events::SettleWatch::from_parts(
                rx,
                None,
                Vec::new(),
                Vec::new(),
            ));
        }
        if !self.daemon.event_settle_available().await {
            return None;
        }
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let mut tasks = Vec::new();
        let mut guards: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
        let bus = self.target_bus_for_settle(args);
        if let Ok(a11y) = self.daemon.ensure_a11y().await
            && let Some(h) = a11y.watch_change_events(bus.as_deref(), tx.clone()).await
        {
            tasks.push(h);
        }
        if let Some(guard) = self
            .daemon
            .events
            .add_window_activity_listener(&self.daemon, tx.clone())
        {
            guards.push(Box::new(guard));
        }
        if tasks.is_empty() && guards.is_empty() {
            return None;
        }
        Some(a11y_events::SettleWatch::from_parts(
            rx,
            Some(tx),
            tasks,
            guards,
        ))
    }

    /// Sleep `settle_ms`, then snapshot the last-used target window (no screenshot) in `mode`
    /// (`diff` or `full`) and return the text. Preserves the previous snapshot's structural
    /// `ViewOpts` so `desktop_snapshot(include_screenshot=true)` + `observe("diff")` stays in diff mode.
    /// When `prefer_window_key` is true (`pointer:false` background calls), falls back to
    /// `self.window_key` if `last_window_arg` is unset so observing doesn't jump to the focused window.
    async fn observe(
        &mut self,
        mode: &str,
        settle: u64,
        prefer_window_key: bool,
    ) -> Result<String> {
        if settle > 0 {
            tokio::time::sleep(Duration::from_millis(settle)).await;
        }
        let mut args = json!({ "mode": if mode == "full" { "full" } else { "diff" } });
        if let Some(prev) = &self.prev_view {
            if prev.view_opts.verbose {
                args["text_format"] = json!("verbose");
            }
            if prev.view_opts.scope_window {
                args["scope"] = json!("window");
            }
            if prev.view_opts.interactive_only {
                args["interactive_only"] = json!(true);
            }
            if !prev.view_opts.denoise {
                args["denoise"] = json!(false);
            }
            if prev.view_opts.max_tokens != DEFAULT_MAX_TOKENS {
                args["max_tokens"] = json!(prev.view_opts.max_tokens);
            }
            // Not the filter: it was for finding something, and would hide what the action changed.
        }
        // The first view of a lane's window has nothing to compare with: keep it short.
        if self.lane.is_some() && mode != "full" && self.prev_view.is_none() {
            args["max_tokens"] = json!(lanes::FIRST_VIEW_TOKENS);
        }
        let win_arg = self
            .last_window_arg
            .as_deref()
            .filter(|w| *w != "all")
            .or_else(|| {
                prefer_window_key
                    .then(|| self.window_key.as_deref().filter(|k| *k != "all"))
                    .flatten()
            });
        if let Some(w) = win_arg {
            args["window_id"] = json!(w);
        }
        let content = match self.tool_snapshot(&args, None).await {
            Ok(c) => c,
            Err(_) if args.get("window_id").is_some() => {
                // Targeted window likely closed after the action; fall back to focused window.
                self.last_window_arg = None;
                args.as_object_mut().unwrap().remove("window_id");
                self.tool_snapshot(&args, None).await?
            }
            Err(err) => return Err(err),
        };
        let mut text = content
            .first()
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let changes = self.offscreen_changes().await;
        if !changes.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&changes);
        }
        Ok(text)
    }

    async fn tool_batch(
        &mut self,
        args: &Value,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        if lanes::requested(args) {
            return self.tool_lanes(args).await;
        }
        let actions = args
            .get("actions")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Missing required array `actions`"))?;
        if actions.is_empty() || actions.len() > MAX_BATCH_ACTIONS {
            bail!("`actions` must contain 1-{MAX_BATCH_ACTIONS} entries");
        }
        parse_observe_mode(args)?;
        parse_settle_mode(args)?;
        let mut run = self.run_steps(actions, args, Some(input)).await?;
        if !tab::only_tab(actions) {
            self.observe_steps(&mut run, args).await?;
        }
        let report = run.report;
        match (run.failure, run.failed) {
            (Some(msg), _) => bail!("{msg}\n{report}"),
            (None, 0) => Ok(vec![json!({ "type": "text", "text": report })]),
            (None, n) => {
                bail!("batch finished with {n} failed action(s) (stop_on_error=false)\n{report}")
            }
        }
    }

    /// Run the steps of a batch in order. `input` is the batch's access; without it (a lane) every
    /// step takes its own.
    async fn run_steps(
        &mut self,
        actions: &[Value],
        args: &Value,
        mut input: Option<&mut InputAccess<'_>>,
    ) -> Result<StepRun> {
        let mode = parse_observe_mode(args)?.to_string();
        let settle_mode = parse_settle_mode(args)?;
        let what = if self.lane.is_some() { "lane" } else { "batch" };
        let step_delay = step_delay_ms(args);
        let stop_on_error = args
            .get("stop_on_error")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let empty_obj = Value::Object(Default::default());
        let mut report = String::new();
        let mut failure: Option<String> = None;
        let mut failed = 0usize;
        let mut executed = 0usize;
        let mut prev_was_wait = false;
        let mut last_was_bg = false;
        let mut stopped = false;
        let mut batch_activity: Option<activity::ActivityGuard> = None;
        let mut last_auto_watch: Option<a11y_events::SettleWatch> = None;
        self.recent_action_settled_ms = 0;
        self.recent_action_event_settled = false;
        let long_from = tokio::time::Instant::now();
        let stopped_before = self.daemon.activity.check_stop().is_err();
        let mut steps: Vec<batch_report::Step> = Vec::new();

        for (i, action) in actions.iter().enumerate() {
            let tool = action.get("tool").and_then(Value::as_str).unwrap_or("");
            if i > 0 && step_delay > 0 && !prev_was_wait && is_mutating_tool(tool) {
                tokio::time::sleep(Duration::from_millis(step_delay)).await;
            }
            if self.client_gone() {
                failure = Some(format!(
                    "{what} stopped at action {} (`{tool}`): the client disconnected ({i} earlier actions ran)",
                    i + 1
                ));
                stopped = true;
                break;
            }
            // Also before a step the stop does not refuse itself (a wait), and whatever
            // `stop_on_error` says: a stopped lane does nothing more, nor a batch stopped while
            // running (one sent after the stop may still read).
            if (self.lane.is_some() || !stopped_before)
                && let Err(e) = self.daemon.activity.check_stop()
            {
                failure = Some(format!(
                    "{what} stopped at action {} (`{tool}`): {e:#} ({i} earlier actions ran)",
                    i + 1
                ));
                stopped = true;
                break;
            }
            if self.lane.is_some() {
                self.back_to_lane_window();
            } else if i >= SHORT_BATCH_STEPS && long_from.elapsed() >= LONG_BATCH_MAX {
                failure = Some(format!(
                    "batch stopped before action {} (`{tool}`): it ran for {} s, and other input must get its turn ({i} earlier actions ran). Send the rest in a new batch",
                    i + 1,
                    LONG_BATCH_MAX.as_secs()
                ));
                break;
            }
            let from = report.len();
            let mut plain = false;
            // Everything that can fail is a step error: `Err(msg)` stops the batch (or is
            // recorded and skipped past when `stop_on_error` is false).
            let step: std::result::Result<(), String> = async {
                let a = match action.get("args") {
                    None | Some(Value::Null) => &empty_obj,
                    Some(v @ Value::Object(_)) => v,
                    Some(_) => {
                        return Err(format!(
                            "{what} stopped at action {} (`{tool}`): `args` must be a JSON object ({i} earlier actions ran)",
                            i + 1
                        ));
                    }
                };
                // Validate `expect` before the action runs so a typo has no side effects.
                let expect = match action.get("expect").filter(|v| !v.is_null()) {
                    None => None,
                    Some(v) => Some(
                        Condition::parse(v, EXPECT_DEFAULT_TIMEOUT_MS).map_err(|e| {
                            format!(
                                "{what} stopped at action {} (`{tool}`): invalid `expect`: {e:#} ({i} earlier actions ran)",
                                i + 1
                            )
                        })?,
                    ),
                };
                self.recent_action_settled_ms = 0;
                self.recent_action_event_settled = false;
                let step_is_bg = is_background_call(tool, a);
                // When the batch uses `settle: "auto"`, arm a fresh watch right before each
                // non-background step so the trailing observation settles on the final executed
                // step's events (background steps keep their 0.3 EventWatch settle).
                last_auto_watch = if settle_mode == SettleMode::Auto
                    && mode != "none"
                    && !(step_is_bg && a.get("action_settle_ms").is_none())
                {
                    self.start_settle_watch(a).await
                } else {
                    None
                };
                // For a `pointer:false` step, default an unqualified `expect.target` to the
                // background window we act on rather than jumping to the focused window.
                let expect = expect.map(|c| {
                    if let Some(lane) = &self.lane {
                        c.with_default_window(Some(&lane.window))
                    } else if step_is_bg {
                        c.with_default_window(self.window_key.as_deref().filter(|k| *k != "all"))
                    } else {
                        c
                    }
                });
                // `disappears` on an element that never matched would pass vacuously (e.g. a
                // dialog's title given as `target` instead of `window`): check it exists first.
                let absent_before = match &expect {
                    Some(c) if c.is_element_disappears() => self.check_condition(c).await.0,
                    _ => false,
                };
                let result = match input.as_deref_mut() {
                    Some(input) => {
                        self.exec_tool(tool, a, None, input, Some(&mut batch_activity))
                            .await
                    }
                    None => self.exec_lane_step(tool, a, &mut batch_activity).await,
                };
                let content = result.map_err(|err| {
                        format!(
                            "{what} stopped at action {} (`{tool}`): {err:#} ({i} earlier actions ran)",
                            i + 1
                        )
                    })?;
                // A terminal step's reply is its screen: nothing to observe for it.
                let terminal = tool == "desktop_terminal";
                executed += usize::from(!terminal);
                prev_was_wait = matches!(tool, "desktop_wait" | "desktop_wait_for");
                last_was_bg = step_is_bg;
                let line = content
                    .first()
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    .and_then(|t| if terminal { Some(t) } else { t.lines().next() })
                    .unwrap_or("ok");
                let _ = write!(report, "{}. {tool}: {line}", i + 1);
                if let Some(note) = content
                    .first()
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    .and_then(|t| t.lines().find(|l| l.starts_with("(settle:")))
                {
                    let _ = write!(report, " {note}");
                }
                let text = content
                    .first()
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                plain = expect.is_none() && batch_report::is_plain(tool, &content);
                if actions.len() > SHORT_BATCH_STEPS && !terminal {
                    // Grouped or not, a step that stays keeps its notes and warnings.
                    for note in batch_report::notes(text, &content) {
                        let _ = write!(report, " {note}");
                    }
                }
                let Some(c) = expect else {
                    report.push('\n');
                    return Ok(());
                };
                if absent_before {
                    report.push_str(" [expect FAILED]\n");
                    return Err(format!(
                        "{what} stopped at action {} (`{tool}`): expect failed: {} was already true before the action (the target matched nothing; for a dialog or window use expect:{{window:{{title:...}}}}) ({i} earlier actions ran, this one ran too)",
                        i + 1,
                        c.describe()
                    ));
                }
                let out = self.wait_condition(&c, c.timeout_ms).await;
                if out.met {
                    let _ = writeln!(report, " [expect ok {}ms]", out.elapsed_ms);
                    Ok(())
                } else {
                    report.push_str(" [expect FAILED]\n");
                    Err(format!(
                        "{what} stopped at action {} (`{tool}`): expect failed: {} not met within {}ms; last state: {} ({i} earlier actions ran, this one ran too)",
                        i + 1,
                        c.describe(),
                        out.elapsed_ms,
                        out.state
                    ))
                }
            }
            .await;
            if let Err(msg) = step {
                let msg = self.without_foreign_ids(&msg);
                if stop_on_error {
                    failure = Some(msg);
                    break;
                }
                failed += 1;
                let _ = writeln!(report, "{}. {tool}: ERROR {msg}", i + 1);
            }
            steps.push(batch_report::Step {
                number: i + 1,
                from,
                to: report.len(),
                plain,
            });
        }
        if actions.len() > SHORT_BATCH_STEPS && failure.is_none() && failed == 0 {
            report = batch_report::group(&report, &steps);
        }
        Ok(StepRun {
            report,
            failure,
            failed,
            executed,
            stopped,
            last_was_bg,
            auto_watch: last_auto_watch,
            _activity: batch_activity,
        })
    }

    /// Append the observation that follows the steps of a batch or lane.
    async fn observe_steps(&mut self, run: &mut StepRun, args: &Value) -> Result<()> {
        let mode = parse_observe_mode(args)?;
        let settle_mode = parse_settle_mode(args)?;
        if mode != "none" && run.executed > 0 && !run.stopped {
            match settle_mode {
                SettleMode::Auto => {
                    let (settled_ms, sleep_ms) = if self.recent_action_event_settled {
                        (self.recent_action_settled_ms, 0)
                    } else if let Some(mut w) = run.auto_watch.take() {
                        let cap = auto_settle_cap_ms(args);
                        let out = w
                            .settle_quiet(
                                a11y_events::AUTO_QUIET,
                                a11y_events::AUTO_INITIAL_WAIT,
                                Duration::from_millis(cap),
                            )
                            .await;
                        (out.waited.as_millis() as u64, 0)
                    } else {
                        let wait_ms = settle_ms(args).saturating_sub(self.recent_action_settled_ms);
                        (wait_ms, wait_ms)
                    };
                    let extra = match self.observe(mode, sleep_ms, run.last_was_bg).await {
                        Ok(text) => format!("settled_ms={settled_ms}\n{text}"),
                        Err(err) => format!("settled_ms={settled_ms}\nobserve failed: {err:#}"),
                    };
                    let _ = write!(run.report, "{extra}");
                }
                SettleMode::Fixed => {
                    let wait_ms = settle_ms(args).saturating_sub(self.recent_action_settled_ms);
                    let extra = match self.observe(mode, wait_ms, run.last_was_bg).await {
                        Ok(text) => text,
                        Err(err) => format!("observe failed: {err:#}"),
                    };
                    let _ = write!(run.report, "{extra}");
                }
            }
        }
        Ok(())
    }

    /// `--confirm-before`: refuse a click whose target is labelled with a gated word (Publish,
    /// Save, ...) and say how to get it approved. The label is the element's name for
    /// `element_id`/`target`, and the OCR'd text under the point for raw coordinates (vision-only
    /// clients). Fails closed when coordinates can't be read. Keys are not gated.
    async fn check_confirm_gate(
        &self,
        name: &str,
        args: &Value,
        mut input: Option<&mut InputState>,
    ) -> Result<()> {
        let labels = self.daemon.confirm_before();
        if labels.is_empty()
            || !matches!(
                name,
                "desktop_press" | "desktop_double_click" | "desktop_long_press" | "desktop_drag"
            )
        {
            return Ok(());
        }
        let specs: &[(&str, &str, &str, &str)] = if name == "desktop_drag" {
            &[
                ("from_id", "from_target", "x1", "y1"),
                ("to_id", "to_target", "x2", "y2"),
            ]
        } else {
            &[("element_id", "target", "x", "y")]
        };
        let mut seen: Vec<String> = Vec::new();
        for &(id_key, tgt_key, x_key, y_key) in specs {
            let mut local_seen: Vec<String> = Vec::new();
            if let Some(id) = args.get(id_key).and_then(Value::as_str) {
                if let Some(el) = self.elements.get(id) {
                    local_seen.push(el.name.clone());
                }
            } else if let Some(t) = args.get(tgt_key).filter(|v| !v.is_null()) {
                match t {
                    Value::String(s) => local_seen.push(s.clone()),
                    other => {
                        if let Some(n) = other.get("name").and_then(Value::as_str) {
                            local_seen.push(n.to_string());
                        }
                    }
                }
            } else if args.get(x_key).is_some() {
                let (x, y) = self.resolve_target(args, id_key, x_key, y_key)?;
                // The accessibility tree names the button under the point (also for vision-only
                // clients, which never see it); OCR covers apps without a tree. When the tree
                // names nothing gated, OCR still looks: a missed Save published a video.
                #[cfg(debug_assertions)]
                let skip_a11y = std::env::var_os("LINUX_DESKTOP_MCP_DEBUG_GATE_OCR_ONLY").is_some();
                #[cfg(not(debug_assertions))]
                let skip_a11y = false;
                if !skip_a11y {
                    local_seen.extend(self.a11y_names_at(x, y).await);
                }
                if !local_seen
                    .iter()
                    .any(|t| confirm_gate_match(&labels, t).is_some())
                {
                    match self.ocr_text_at(x, y, input.as_deref_mut()).await {
                        Ok(lines) => local_seen.extend(lines),
                        Err(e) if local_seen.is_empty() => bail!(
                            "Can't check what is at ({x}, {y}) for --confirm-before ({e:#}). If this \
                             click publishes, saves or posts, ask the user with desktop_request_screen \
                             instead."
                        ),
                        Err(_) => {}
                    }
                }
            }
            seen.extend(local_seen);
        }
        #[cfg(debug_assertions)]
        eprintln!("confirm gate: {name} saw {seen:?}");
        if let Some(text) = seen
            .iter()
            .find(|t| confirm_gate_match(&labels, t).is_some())
        {
            let step = json!({ "tool": name, "args": args });
            bail!(
                "Clicking `{}` needs the user's approval first (--confirm-before {}). Ask with \
                 desktop_request_screen: the window_id, a reason saying what this click will do, \
                 and steps [{step}]. The user sees the click on the approval card and it runs only \
                 if they allow it. No input was sent.",
                text.trim(),
                labels.join("|"),
            );
        }
        Ok(())
    }

    /// Check `--confirm-before` when a non-press tool (`desktop_focus`, `desktop_type`) is about
    /// to fall back to clicking an element with the real pointer.
    fn check_confirm_gate_element(&self, name: &str, args: &Value, el_name: &str) -> Result<()> {
        if self.in_screen_lease {
            return Ok(());
        }
        let labels = self.daemon.confirm_before();
        if labels.is_empty() {
            return Ok(());
        }
        if confirm_gate_match(&labels, el_name).is_some() {
            let step = json!({ "tool": "desktop_press", "args": args });
            bail!(
                "Clicking `{}` needs the user's approval first (--confirm-before {}). Ask with \
                 desktop_request_screen: the window_id, a reason saying what this click will do, \
                 and steps [{step}]. The user sees the click on the approval card and it runs only \
                 if they allow it. No input was sent.",
                el_name.trim(),
                labels.join("|"),
            );
        }
        let _ = name;
        Ok(())
    }

    /// Poll a radio button for up to 1.5 s after a background press: true once it is checked.
    async fn radio_became_checked(&self, bus: &str, path: &str) -> bool {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            match self.daemon.element_checked(bus, path).await {
                Some(true) => return true,
                Some(false) => {}
                None => return true,
            }
        }
        false
    }

    /// Whether pressing `el` opens a Qt dropdown in a window on a hidden workspace. Its popup takes
    /// the keyboard focus from the user, and the choice can't be committed there anyway.
    async fn opens_hidden_qt_dropdown(&self, el: &UiElement) -> bool {
        if el.role != "combo box" || self.in_screen_lease {
            return false;
        }
        let (Ok(windows), Ok(Some(visible))) = tokio::join!(
            self.daemon.backend.list_windows(),
            self.daemon.backend.visible_workspaces()
        ) else {
            return false;
        };
        let hidden = windows.iter().any(|w| {
            Some(w.id.as_str()) == self.window_key.as_deref() && !visible.contains(&w.workspace)
        });
        hidden
            && self
                .daemon
                .element_actions(&el.bus, &el.path)
                .await
                .iter()
                .any(|a| a.trim() == "ShowMenu")
    }

    /// After a background press on a dropdown's option: the other option the dropdown still shows,
    /// if the press did not commit (Qt5 reports success and only highlights the item). `None` when
    /// it took, or when the dropdown isn't named after its choice, so nothing can be told.
    async fn option_not_taken(&self, item: &UiElement) -> Option<String> {
        if item.role != "list item" {
            return None;
        }
        let all = self.elements.elements();
        let combo_of = |e: &UiElement| {
            let mut at = e.parent;
            for _ in 0..4 {
                let i = at?;
                let up = all.get(i)?;
                if up.role == "combo box" {
                    return Some(i);
                }
                at = up.parent;
            }
            None
        };
        let combo = combo_of(item)?;
        let shown = all[combo].match_name().trim().to_string();
        let wanted = item.match_name().trim();
        let names_another_option = shown != wanted
            && all.iter().any(|e| {
                e.role == "list item"
                    && e.match_name().trim() == shown
                    && combo_of(e) == Some(combo)
            });
        if shown.is_empty() || !names_another_option {
            return None;
        }
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = self
                .daemon
                .element_name(&all[combo].bus, &all[combo].path)
                .await?;
            if now.trim() != shown {
                return None;
            }
        }
        Some(shown)
    }

    /// Whether `desktop_type`'s target is a browser address bar (Firefox: combo box "Search with
    /// Google or enter address").
    fn targets_address_bar(&self, args: &Value) -> bool {
        let is_bar = |role: &str, name: &str| {
            role == "combo box" && name.to_lowercase().contains("enter address")
        };
        if let Some(id) = args.get("element_id").and_then(Value::as_str) {
            return self
                .elements
                .get(id)
                .is_some_and(|e| is_bar(&e.role, &e.name));
        }
        false
    }

    /// Screen centre of `el` now: re-walk the session window (shown by a lease) and find the same
    /// accessible object. Retries briefly while the page lays out after being shown.
    async fn live_center(&self, el: &crate::a11y::element_map::UiElement) -> Option<(i32, i32)> {
        let a11y = self.daemon.ensure_a11y().await.ok()?;
        let mut scrolled = false;
        for _ in 0..5 {
            let ws = self.daemon.backend.list_windows().await.ok()?;
            let win = ws
                .iter()
                .find(|w| Some(w.id.as_str()) == self.window_key.as_deref())?;
            if let Ok(snap) = a11y
                .snapshot_window_in(Some(win), &ws, 2000, crate::a11y::DEFAULT_MAX_DEPTH)
                .await
                && let Some(now) = snap
                    .elements
                    .elements()
                    .iter()
                    .find(|e| e.bus == el.bus && e.path == el.path)
            {
                if !now.offscreen && now.rect.width > 1 && now.rect.height > 1 {
                    return Some(now.rect.center());
                }
                // Scrolled out of view: have the app scroll it in (once), then look again.
                if now.offscreen && !scrolled {
                    scrolled = a11y.scroll_into_view(&el.bus, &el.path).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        None
    }

    /// Name of the smallest named element under screen point `(x, y)` in the window there (the
    /// focused window when it contains the point), from a fresh accessibility walk.
    async fn a11y_names_at(&self, x: i32, y: i32) -> Vec<String> {
        self.a11y_names_at_inner(x, y).await.unwrap_or_default()
    }

    /// Names of every on-screen element under `(x, y)` (a button, its label, its containers) in
    /// the window a click there lands on. A full target walk: a big page (YouTube Studio) can
    /// put the button past a display snapshot's element budget.
    async fn a11y_names_at_inner(&self, x: i32, y: i32) -> Option<Vec<String>> {
        let a11y = self.daemon.ensure_a11y().await.ok()?;
        let ws = self.daemon.backend.list_windows().await.ok()?;
        // A click lands on a window of a visible workspace; hidden ones may cover the same point.
        let visible = self
            .daemon
            .backend
            .visible_workspaces()
            .await
            .ok()
            .flatten();
        let on_screen = |w: &&WindowInfo| {
            w.rect.contains(x, y) && visible.as_ref().is_none_or(|v| v.contains(&w.workspace))
        };
        let win = ws
            .iter()
            .filter(on_screen)
            .find(|w| w.focused)
            .or_else(|| ws.iter().find(on_screen))?;
        let snap = a11y
            .snapshot_window_opts(
                Some(win),
                &ws,
                targets::WALK_MAX_ELEMENTS,
                crate::a11y::DEFAULT_MAX_DEPTH,
                true,
            )
            .await
            .ok()?;
        #[cfg(debug_assertions)]
        eprintln!(
            "confirm gate: walk of `{}` visited={} elements={} at ({x}, {y})",
            win.title,
            snap.visited_nodes,
            snap.elements.elements().len()
        );
        let mut hits: Vec<&crate::a11y::element_map::UiElement> = snap
            .elements
            .elements()
            .iter()
            .filter(|e| !e.offscreen && !e.name.trim().is_empty() && e.rect.contains(x, y))
            .collect();
        // Smallest first: the button before the dialog around it.
        hits.sort_by_key(|e| u64::from(e.rect.width) * u64::from(e.rect.height));
        Some(hits.into_iter().map(|e| e.name.clone()).collect())
    }

    /// OCR the text lines under screen point `(x, y)` (a 320x48 box around it).
    async fn ocr_text_at(
        &self,
        x: i32,
        y: i32,
        input: Option<&mut InputState>,
    ) -> Result<Vec<String>> {
        let bounds = self.daemon.desktop_bounds_cached().await?;
        let rect = ocr_box(x, y, bounds);
        #[cfg(not(test))]
        self.park_pointer_off(rect, bounds, input).await;
        #[cfg(test)]
        let _ = input;
        let img = self.daemon.backend.capture_screen(Some(rect)).await?;
        let (w, h) = img.dimensions();
        if w == 0 || h == 0 {
            bail!("empty capture");
        }
        #[cfg(test)]
        let tsv = match self.daemon.fake_ocr_tsv() {
            Some(fake) => fake,
            None => ocr::run_tesseract_tsv(&img).await?,
        };
        #[cfg(not(test))]
        let tsv = ocr::run_tesseract_tsv(&img).await?;
        #[cfg_attr(test, allow(unused_mut))]
        let mut lines = ocr::map_lines_to_screen(&ocr::parse_tsv(&tsv, 40.0), rect, w, h);
        // Light text on a coloured button (white on blue) reads as nothing in the plain pass:
        // try a 3x enlarged, thresholded, inverted copy too.
        #[cfg(not(test))]
        if !lines.iter().any(|l| l.rect.contains(x, y)) {
            let big = ocr_contrast_pass(&img);
            if let Ok(tsv2) = ocr::run_tesseract_tsv(&big).await {
                let (bw, bh) = big.dimensions();
                lines.extend(ocr::map_lines_to_screen(
                    &ocr::parse_tsv(&tsv2, 40.0),
                    rect,
                    bw,
                    bh,
                ));
            }
        }
        #[cfg_attr(test, allow(unused_mut))]
        let mut texts: Vec<String> = lines
            .into_iter()
            .filter(|l| {
                let r = l.rect;
                r.x - 8 <= x
                    && x < r.x + r.width as i32 + 8
                    && r.y - 8 <= y
                    && y < r.y + r.height as i32 + 8
            })
            .map(|l| l.text)
            .collect();
        // Page-layout OCR reads nothing on YouTube's dark-mode pill buttons (a gated Save went
        // through): read the label in a tight box around the point as one line too.
        #[cfg(not(test))]
        {
            let tight = Rect::new(x - 60, y - 20, 120, 40);
            let (ox, oy) = (tight.x - rect.x, tight.y - rect.y);
            let (x0, y0) = (ox.clamp(0, w as i32) as u32, oy.clamp(0, h as i32) as u32);
            let x1 = ((ox + 120).clamp(0, w as i32) as u32).max(x0);
            let y1 = ((oy + 40).clamp(0, h as i32) as u32).max(y0);
            if x1 - x0 >= 16 && y1 - y0 >= 8 {
                let crop = image::imageops::crop_imm(&img, x0, y0, x1 - x0, y1 - y0).to_image();
                if let Ok(t) = ocr::run_tesseract_line(&ocr_point_pass(&crop)).await
                    && !t.is_empty()
                {
                    texts.push(t);
                }
            }
        }
        Ok(texts)
    }

    /// Screenshots include the pointer, and a button under it changes colour: a pointer left on
    /// a Save button (an agent clicking the same spot) made OCR read "k@h" instead of "Save".
    /// Move it just outside `rect` and let the hover clear; the click moves it back.
    #[cfg(not(test))]
    async fn park_pointer_off(&self, rect: Rect, bounds: Rect, input: Option<&mut InputState>) {
        let Ok(Some((px, py))) = self.daemon.backend.cursor_pos().await else {
            return;
        };
        let near = Rect::new(rect.x - 24, rect.y - 24, rect.width + 48, rect.height + 48);
        if !near.contains(px, py) {
            return;
        }
        let above = rect.y - 32;
        let below = rect.y + rect.height as i32 + 32;
        let ty = if above >= bounds.y {
            above
        } else {
            below.min(bounds.y + bounds.height as i32 - 1)
        };
        let moved = match input {
            Some(inp) => inp.move_pointer_for_restore(&self.daemon, px, ty).await,
            None => match tokio::time::timeout(
                Duration::from_millis(500),
                self.daemon.input_lock.write(),
            )
            .await
            {
                Ok(mut inp) => inp.move_pointer_for_restore(&self.daemon, px, ty).await,
                Err(_) => return,
            },
        };
        if moved.is_ok() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub(super) fn resolve_target(
        &self,
        args: &Value,
        id_key: &str,
        x_key: &str,
        y_key: &str,
    ) -> Result<(i32, i32)> {
        if let Some(el_id) = args.get(id_key).and_then(Value::as_str) {
            let el = self.elements.get(el_id).ok_or_else(|| {
                anyhow!(
                    "Unknown element: `{el_id}` is unknown or stale in this session (run `desktop_snapshot` first)"
                )
            })?;
            if el.offscreen {
                bail!("{}", offscreen_no_click(&el.name));
            }
            return Ok(el.rect.center());
        }
        let x = args.get(x_key).and_then(Value::as_i64).ok_or_else(|| {
            anyhow!("Provide either `{id_key}` or integer `{x_key}` and `{y_key}`")
        })?;
        let y = args.get(y_key).and_then(Value::as_i64).ok_or_else(|| {
            anyhow!("Provide either `{id_key}` or integer `{x_key}` and `{y_key}`")
        })?;
        match args.get("coord_space").and_then(Value::as_str) {
            None | Some("screen") => {
                let xi = i32::try_from(x).context("Coordinate `x` out of i32 range")?;
                let yi = i32::try_from(y).context("Coordinate `y` out of i32 range")?;
                Ok((xi, yi))
            }
            Some("screenshot") => {
                let shot = self.last_shot.as_ref().ok_or_else(|| {
                    anyhow!(
                        "coord_space=\"screenshot\" requires a prior `desktop_snapshot` with include_screenshot=true"
                    )
                })?;
                shot.to_screen_checked(x, y)
            }
            Some(other) => {
                bail!("Invalid coord_space `{other}` (use \"screen\" or \"screenshot\")")
            }
        }
    }

    async fn tool_list_windows(&self, prefetched: Option<Vec<WindowInfo>>) -> Result<Vec<Value>> {
        let windows = match prefetched {
            Some(ws) => ws,
            None => self.daemon.backend.list_windows().await?,
        };
        let text = serde_json::to_string(&windows)?;
        Ok(vec![json!({ "type": "text", "text": text })])
    }

    fn element_for(&self, id: &str) -> Result<crate::a11y::element_map::UiElement> {
        self.elements.get(id).cloned().ok_or_else(|| {
            anyhow!(
                "Unknown element: `{id}` is unknown or stale in this session (run `desktop_snapshot` first)"
            )
        })
    }

    /// `--allow-workspace` check for input aimed at an element: the window owning the session's
    /// snapshot must be on an allowed workspace (used for `pointer:false` and element-targeted
    /// focus/type). Elements from an all-windows snapshot are refused.
    async fn check_target_window(&self, prefetched: Option<&[WindowInfo]>) -> Result<()> {
        let allowed = self.daemon.allowed_workspaces();
        if allowed.is_empty() {
            return Ok(());
        }
        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.daemon.backend.list_windows().await?;
                &owned
            }
        };
        if let Some(reason) =
            target_window_block_reason(&allowed, windows, self.window_key.as_deref())
        {
            bail!("{reason}");
        }
        Ok(())
    }

    /// Before real input aimed at the session's window (auto mode after a background refusal,
    /// or element typing): make that window the focused one and verify it. Refuses when the
    /// window is on a hidden workspace, where the input would land on the visible screen instead.
    /// Returns a note for the reply ("" when the window already had focus or is unknown).
    async fn focus_for_real_input(
        &mut self,
        why: Option<&str>,
        input: &mut InputAccess<'_>,
    ) -> Result<String> {
        let was_shared = input.is_shared();
        self.switch_to_exclusive("auto", input).await?;
        if !self.in_screen_lease {
            self.daemon.check_no_pending_screen_request()?;
            self.check_handover_for_real_input("auto", &Value::Null, None, input.state_opt())
                .await?;
        }
        let Some(key) = self.window_key.clone().filter(|k| k != "all") else {
            return Ok(String::new());
        };
        let because = why.map_or_else(String::new, |w| {
            format!(" (background input was refused: {w})")
        });
        let windows = self.daemon.backend.list_windows().await?;
        if was_shared {
            input.windows_at_switch = Some(windows.clone());
        }
        if !self.in_screen_lease
            && let Some(ho) = self.daemon.screen_requests.active_handover()
            && ho.session_id == self.session_id
            && !windows.iter().any(|w| w.id == key && ho.matches_window(w))
        {
            bail!(
                "Input blocked: during a handover, input is confined to `{}` ({})",
                ho.window_class,
                ho.window_id
            );
        }
        let win = windows
            .iter()
            .find(|w| w.id == key)
            .cloned()
            .ok_or_else(|| {
                anyhow!("The snapshot's window is gone{because}; snapshot again. No input was sent")
            })?;
        if win.focused {
            self.key_window = Some(key);
            self.escalate_to_real_input(&win.class);
            return Ok(String::new());
        }
        if let Ok(Some(visible)) = self.daemon.backend.visible_workspaces().await
            && !visible.contains(&win.workspace)
        {
            bail!(
                "`{}` is on hidden workspace {}, where real input cannot reach it{because}. No input was sent. Call `desktop_request_screen` with the needed steps for a click or two, or ask for a handover (`mode: \"handover\"`, `reason`, `estimate_s`) if more steps will need real input",
                win.class,
                win.workspace
            );
        }
        self.daemon.backend.focus_window(&key).await?;
        for _ in 0..10 {
            if self
                .daemon
                .backend
                .list_windows()
                .await?
                .iter()
                .any(|w| w.id == key && w.focused)
            {
                self.key_window = Some(key);
                self.escalate_to_real_input(&win.class);
                return Ok(format!("focused `{}` first", win.class));
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        bail!(
            "Focusing `{}` did not take{because}. No input was sent",
            win.class
        )
    }

    /// Auto mode is about to send real input: show the controlling border for the rest of the
    /// call (the call was published as background work).
    fn escalate_to_real_input(&mut self, class: &str) {
        if self.escalation.is_none() {
            self.escalation = Some(self.daemon.activity.begin_for(
                activity::Activity::Controlling,
                class,
                &self.client_name,
            ));
        }
    }

    /// How the overlay should show `name(args)`, given its plain classification `kind`: work the
    /// user cannot see (background input, a window on a hidden workspace, calls that read no
    /// screen at all) is [`activity::Activity::Background`] (a corner badge, no border).
    async fn overlay_activity(
        &self,
        name: &str,
        args: &Value,
        kind: activity::Activity,
        windows: Option<&[WindowInfo]>,
    ) -> activity::Activity {
        use activity::Activity;
        if matches!(
            name,
            "desktop_list_windows"
                | "desktop_cursor"
                | "desktop_review"
                | "desktop_wait"
                | "desktop_request_screen"
        ) || (is_mutating_call(name, args) && is_background_call(name, args))
        {
            return Activity::Background;
        }
        let spec = args
            .get("window_id")
            .or_else(|| args.get("window"))
            .and_then(Value::as_str)
            .or_else(|| args.pointer("/target/window").and_then(Value::as_str))
            .filter(|s| !s.is_empty() && *s != "all")
            .or_else(|| self.window_key.as_deref().filter(|k| *k != "all"));
        let (Some(spec), Some(windows)) = (spec, windows) else {
            return kind;
        };
        // Keys and pointer-mode input go to the focused window, wherever the snapshot was.
        if kind == Activity::Controlling && !is_background_call(name, args) {
            return kind;
        }
        let Some(win) = windows_matching(windows, spec).first().copied() else {
            return kind;
        };
        match self.daemon.backend.visible_workspaces().await {
            Ok(Some(visible)) if !visible.contains(&win.workspace) => Activity::Background,
            _ => kind,
        }
    }

    /// After a real click: keys now belong to whichever window took focus.
    async fn remember_focus_after_click(&mut self) {
        if let Ok(ws) = self.daemon.backend.list_windows().await {
            self.key_window = ws.into_iter().find(|w| w.focused).map(|w| w.id);
        }
    }

    /// Refuse keystrokes when keyboard focus left the window this session last focused or
    /// clicked: the user may have switched to it and be typing there.
    async fn check_key_focus(&mut self) -> Result<()> {
        let active_ho = (!self.in_screen_lease)
            .then(|| self.daemon.screen_requests.active_handover())
            .flatten()
            .filter(|h| h.session_id == self.session_id);
        let windows = self.daemon.backend.list_windows().await?;
        let focused = windows.iter().find(|w| w.focused);
        if let Some(ho) = active_ho {
            let ok = focused.is_some_and(|f| ho.matches_window(f));
            if ok {
                if let Some(f) = focused {
                    self.key_window = Some(f.id.clone());
                }
                return Ok(());
            }
            let now = focused.map_or("no window", |f| f.class.as_str());
            bail!(
                "Input blocked: focus is on `{now}`, not handover window `{}` ({}); no keys were sent",
                ho.window_class,
                ho.window_id
            );
        }
        let Some(want) = self.key_window.clone() else {
            return Ok(());
        };
        if focused.is_some_and(|f| f.id == want) {
            return Ok(());
        }
        // In an approved lease the user handed over the screen: a dialog of the same app taking
        // focus (a file picker opened by the click) is where the next keys belong.
        if self.in_screen_lease
            && let Some(f) = focused
            && let Some(w) = windows.iter().find(|w| w.id == want)
            && f.pid.is_some()
            && f.pid == w.pid
        {
            self.key_window = Some(f.id.clone());
            return Ok(());
        }
        if let Some(f) = focused
            && let Some(w) = windows.iter().find(|w| w.id == want)
            && self.opened_by_last_input(f, w)
        {
            self.key_window = Some(f.id.clone());
            return Ok(());
        }
        let now = focused.map_or_else(
            || "no window".to_string(),
            |f| {
                format!(
                    "`{}` ({})",
                    f.class,
                    f.title.chars().take(40).collect::<String>()
                )
            },
        );
        if let Some(w) = windows.iter().find(|w| w.id == want) {
            let on_hidden = self
                .daemon
                .backend
                .visible_workspaces()
                .await
                .ok()
                .flatten()
                .is_some_and(|vis| !vis.contains(&w.workspace));
            if on_hidden {
                bail!(
                    "Keyboard focus moved to {now}, away from `{}` (on hidden workspace {}); the user may be using it. No keys were sent. Use `desktop_request_screen` with the needed steps for a click or two, or ask for a handover (`mode: \"handover\"`, `reason`, `estimate_s`) if more steps will need real input",
                    w.class,
                    w.workspace
                );
            }
            bail!(
                "Keyboard focus moved to {now}, away from `{}` where you last acted; the user may be using it. No keys were sent. Call desktop_focus on the window you mean, then retry",
                w.class
            );
        }
        self.key_window = None;
        bail!(
            "The window you last acted on is gone and {now} has focus. No keys were sent; repeat the call to send them to {now}"
        )
    }

    /// Enforce §3.1 canvas guards (locked screen refuses and hides items; read-only, panic stop,
    /// and workspace guard do not block `overlay_*`), then verify a renderer is connected.
    async fn check_canvas_ready(&self) -> Result<bool> {
        if let Err(err) = self.daemon.lock_guard().check_unlocked().await {
            self.daemon.canvas.sync_lock_state(&self.daemon, true);
            return Err(err);
        }
        self.daemon.canvas.sync_lock_state(&self.daemon, false);
        Ok(self.daemon.canvas.ensure_connected(&self.daemon).await)
    }

    fn parse_bubble_anchor(&self, args: &Value) -> Result<crate::overlay::protocol::CanvasAnchor> {
        use crate::overlay::protocol::{AnchorSide, CanvasAnchor};
        match args.get("anchor") {
            None | Some(Value::Null) => Ok(CanvasAnchor::Corner),
            Some(Value::String(s)) if s == "corner" => Ok(CanvasAnchor::Corner),
            Some(Value::String(el_id)) => {
                if self.daemon.vision_only() {
                    bail!(
                        "vision-only mode: `anchor` element_id is not available (use \"corner\" or {{\"x\", \"y\"}})"
                    );
                }
                let Some(el) = self.elements.get(el_id) else {
                    bail!("Unknown element: `{el_id}` is unknown or stale in this session");
                };
                if !self.shown_ids.contains(el_id) {
                    bail!(
                        "`{el_id}` was never shown to you in this session. Use an ID from a snapshot, \"corner\", or {{\"x\", \"y\"}}"
                    );
                }
                Ok(CanvasAnchor::NearRect {
                    x: el.rect.x,
                    y: el.rect.y,
                    width: el.rect.width,
                    height: el.rect.height,
                    side: AnchorSide::Below,
                })
            }
            Some(Value::Object(obj)) => {
                let x = obj
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("`anchor.x` must be an integer"))?;
                let y = obj
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("`anchor.y` must be an integer"))?;
                let (sx, sy) = (
                    i32::try_from(x).context("`anchor.x` out of range")?,
                    i32::try_from(y).context("`anchor.y` out of range")?,
                );
                Ok(CanvasAnchor::Point { x: sx, y: sy })
            }
            Some(_) => {
                bail!("`anchor` must be \"corner\", an element_id string, or {{\"x\", \"y\"}}")
            }
        }
    }

    /// `overlay_bubble`: show or stream an on-screen companion bubble with optional choices & `[Stop]`.
    async fn tool_overlay_bubble(&mut self, args: &Value) -> Result<Vec<Value>> {
        use crate::overlay::protocol::{BubbleSpec, BubbleStatus, CanvasItemKind};

        if !self.check_canvas_ready().await? {
            return Ok(vec![json!({
                "type": "text",
                "text": json!({"supported": false}).to_string()
            })]);
        }

        let raw_text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `text`"))?;
        let text = canvas::validate_text(raw_text)?;
        let explicit_id = match args.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`id` must be a string"),
        };
        let streaming = match args.get("streaming") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`streaming` must be a boolean"),
        };
        let status = match args.get("status") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(match s.as_str() {
                "thinking" => BubbleStatus::Thinking,
                "speaking" => BubbleStatus::Speaking,
                "acting" => BubbleStatus::Acting,
                "asking" => BubbleStatus::Asking,
                other => bail!(
                    "Invalid `status` `{other}`: expected thinking, speaking, acting, or asking"
                ),
            }),
            Some(_) => bail!("`status` must be a string"),
        };
        let anchor = self.parse_bubble_anchor(args)?;
        let choices = canvas::parse_choices(args)?;
        let show_stop = match args.get("show_stop") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`show_stop` must be a boolean"),
        };
        let wait = match args.get("wait") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`wait` must be a boolean"),
        };
        let timeout_ms = canvas::parse_timeout_ms(args)?;
        let default_ttl = if wait {
            timeout_ms
        } else {
            canvas::DEFAULT_TTL_MS
        };
        let ttl_ms = canvas::parse_ttl_ms(args, default_ttl)?;

        let spec = CanvasItemKind::Bubble(BubbleSpec {
            text,
            streaming,
            status,
            anchor,
            choices,
            show_stop,
        });
        let (id, rx) = self.daemon.canvas.upsert(
            &self.daemon,
            self.session_id,
            explicit_id,
            "b",
            spec,
            Some(ttl_ms),
            wait,
        )?;

        let out = if wait {
            let rx = rx.expect("wait=true produces receiver");
            self.daemon
                .canvas
                .wait_for_choice(&self.daemon, self.session_id, &id, rx, timeout_ms)
                .await
        } else {
            json!({
                "supported": true,
                "id": id,
                "ttl_ms": ttl_ms
            })
        };
        Ok(vec![json!({ "type": "text", "text": out.to_string() })])
    }

    /// `overlay_clear`: remove one of this session's canvas items by `id`, or all of them if omitted.
    async fn tool_overlay_clear(&mut self, args: &Value) -> Result<Vec<Value>> {
        if !self.check_canvas_ready().await? {
            return Ok(vec![json!({
                "type": "text",
                "text": json!({"supported": false}).to_string()
            })]);
        }
        let id = match args.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`id` must be a string"),
        };
        let cleared = self
            .daemon
            .canvas
            .clear(&self.daemon, self.session_id, id)?;
        Ok(vec![json!({
            "type": "text",
            "text": json!({ "supported": true, "cleared": cleared }).to_string()
        })])
    }

    fn resolve_canvas_point(&self, args: &Value, x_key: &str, y_key: &str) -> Result<(i32, i32)> {
        let x = args
            .get(x_key)
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing integer `{x_key}`"))?;
        let y = args
            .get(y_key)
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing integer `{y_key}`"))?;
        match args.get("coord_space").and_then(Value::as_str) {
            None | Some("screen") => Ok((
                i32::try_from(x).context("coordinate out of range")?,
                i32::try_from(y).context("coordinate out of range")?,
            )),
            Some("screenshot") => {
                let shot = self.last_shot.ok_or_else(|| {
                    anyhow!(
                        "coord_space=\"screenshot\" requires a prior screenshot in this session"
                    )
                })?;
                shot.to_screen_checked(x, y)
            }
            Some(other) => {
                bail!("Invalid `coord_space` `{other}`: expected \"screen\" or \"screenshot\"")
            }
        }
    }

    fn canvas_rect_for_near_id(&self, near_id: &str) -> Result<Rect> {
        use crate::overlay::protocol::{CanvasAnchor, CanvasItemKind, DrawShape};
        if let Some(owned) = self.daemon.canvas.get_owned_spec(self.session_id, near_id) {
            let rect = match owned.kind {
                CanvasItemKind::Bubble(b) => match b.anchor {
                    CanvasAnchor::Point { x, y } => Rect::new(x, y, 360, 120),
                    CanvasAnchor::NearRect {
                        x,
                        y,
                        width,
                        height,
                        ..
                    } => Rect::new(x, y, width, height),
                    CanvasAnchor::Corner => Rect::new(1500, 900, 360, 120),
                },
                CanvasItemKind::Text(t) => match t.anchor {
                    CanvasAnchor::Point { x, y } => Rect::new(x, y, t.max_width, 120),
                    CanvasAnchor::NearRect {
                        x,
                        y,
                        width,
                        height,
                        ..
                    } => Rect::new(x, y, width, height),
                    CanvasAnchor::Corner => Rect::new(1500, 900, t.max_width, 120),
                },
                CanvasItemKind::Image(img) => {
                    Rect::new(img.x, img.y, img.image_width + 24, img.image_height + 56)
                }
                CanvasItemKind::Draw(d) => match d.shape {
                    DrawShape::Point { x, y } => Rect::new(x - 12, y - 12, 24, 24),
                    DrawShape::Box {
                        x,
                        y,
                        width,
                        height,
                    } => Rect::new(x, y, width, height),
                    DrawShape::Circle { x, y, radius } => {
                        let r = radius as i32;
                        Rect::new(x - r, y - r, radius * 2, radius * 2)
                    }
                    DrawShape::Arrow { x1, y1, x2, y2 } => {
                        let min_x = x1.min(x2);
                        let min_y = y1.min(y2);
                        Rect::new(
                            min_x,
                            min_y,
                            (x1.max(x2) - min_x).max(1) as u32,
                            (y1.max(y2) - min_y).max(1) as u32,
                        )
                    }
                },
            };
            return Ok(rect);
        }
        if self.daemon.vision_only() {
            bail!(
                "vision-only mode: `near_id` element lookup is not available (pass x/y coordinates or an existing canvas id)"
            );
        }
        let Some(el) = self.elements.get(near_id) else {
            bail!("Unknown element: `{near_id}` is unknown or stale in this session");
        };
        if !self.shown_ids.contains(near_id) {
            bail!("`{near_id}` was never shown to you in this session");
        }
        Ok(el.rect)
    }

    /// `overlay_text`: show a floating markdown text card on screen (pinned or timed).
    async fn tool_overlay_text(&mut self, args: &Value) -> Result<Vec<Value>> {
        use crate::overlay::protocol::{AnchorSide, CanvasAnchor, CanvasItemKind, TextSpec};

        if !self.check_canvas_ready().await? {
            return Ok(vec![json!({
                "type": "text",
                "text": json!({"supported": false}).to_string()
            })]);
        }

        let raw_text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `text`"))?;
        let text = canvas::validate_text(raw_text)?;
        let explicit_id = match args.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`id` must be a string"),
        };
        let side = match args.get("side") {
            None | Some(Value::Null) => AnchorSide::Below,
            Some(Value::String(s)) => match s.as_str() {
                "above" => AnchorSide::Above,
                "below" => AnchorSide::Below,
                "left" => AnchorSide::Left,
                "right" => AnchorSide::Right,
                other => bail!("Invalid `side` `{other}`: expected above, below, left, or right"),
            },
            Some(_) => bail!("`side` must be a string"),
        };
        let anchor = if let Some(near_id) = args
            .get("near_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let r = self.canvas_rect_for_near_id(near_id)?;
            CanvasAnchor::NearRect {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
                side,
            }
        } else if args.get("x").is_some_and(|v| !v.is_null())
            || args.get("y").is_some_and(|v| !v.is_null())
        {
            let (x, y) = self.resolve_canvas_point(args, "x", "y")?;
            CanvasAnchor::Point { x, y }
        } else {
            CanvasAnchor::Corner
        };

        let max_width = match args.get("max_width") {
            None | Some(Value::Null) => 360,
            Some(v) => {
                let n = v
                    .as_i64()
                    .ok_or_else(|| anyhow!("`max_width` must be an integer"))?;
                if n <= 0 {
                    bail!("`max_width` must be positive");
                }
                (n as u32).clamp(160, 800)
            }
        };
        let pinned = match args.get("pinned") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`pinned` must be a boolean"),
        };
        let ttl_ms = if pinned {
            None
        } else {
            Some(canvas::parse_ttl_ms(args, canvas::DEFAULT_TTL_MS)?)
        };

        let spec = CanvasItemKind::Text(TextSpec {
            text,
            anchor,
            max_width,
            pinned,
        });
        let (id, _) = self.daemon.canvas.upsert(
            &self.daemon,
            self.session_id,
            explicit_id,
            "t",
            spec,
            ttl_ms,
            false,
        )?;
        let out = json!({
            "supported": true,
            "id": id,
            "pinned": pinned,
            "ttl_ms": ttl_ms
        });
        Ok(vec![json!({ "type": "text", "text": out.to_string() })])
    }

    /// `overlay_image`: display a validated local PNG/JPEG regular file (≤20 MiB) on screen.
    /// Image bytes are sent only over `overlay.sock` and never returned to the MCP client.
    async fn tool_overlay_image(&mut self, args: &Value) -> Result<Vec<Value>> {
        use crate::overlay::protocol::{CanvasItemKind, ImageSpec};

        if !self.check_canvas_ready().await? {
            return Ok(vec![json!({
                "type": "text",
                "text": json!({"supported": false}).to_string()
            })]);
        }

        let path_str = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `path`"))?;
        let (x, y) = self.resolve_canvas_point(args, "x", "y")?;
        let explicit_id = match args.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`id` must be a string"),
        };
        let max_width = match args.get("max_width") {
            None | Some(Value::Null) => canvas::DEFAULT_IMAGE_MAX_W,
            Some(v) => {
                let n = v
                    .as_i64()
                    .ok_or_else(|| anyhow!("`max_width` must be an integer"))?;
                if n <= 0 {
                    bail!("`max_width` must be positive");
                }
                (n as u32).clamp(32, canvas::HARD_IMAGE_MAX_W)
            }
        };
        let max_height = match args.get("max_height") {
            None | Some(Value::Null) => canvas::DEFAULT_IMAGE_MAX_H,
            Some(v) => {
                let n = v
                    .as_i64()
                    .ok_or_else(|| anyhow!("`max_height` must be an integer"))?;
                if n <= 0 {
                    bail!("`max_height` must be positive");
                }
                (n as u32).clamp(32, canvas::HARD_IMAGE_MAX_H)
            }
        };
        let caption = match args.get("caption") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let clean = canvas::validate_short_text(s, canvas::MAX_CAPTION_CHARS, "caption")?;
                (!clean.is_empty()).then_some(clean)
            }
            Some(_) => bail!("`caption` must be a string"),
        };
        let pinned = match args.get("pinned") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`pinned` must be a boolean"),
        };
        let ttl_ms = if pinned {
            None
        } else {
            Some(canvas::parse_ttl_ms(args, canvas::DEFAULT_TTL_MS)?)
        };

        let path_owned = PathBuf::from(path_str);
        let validated = tokio::task::spawn_blocking(move || {
            canvas::load_validated_image(&path_owned, max_width, max_height)
        })
        .await
        .context("overlay_image worker failed")??;

        let (w, h) = (validated.width, validated.height);
        let spec = CanvasItemKind::Image(ImageSpec {
            png_base64: validated.png_base64,
            image_width: w,
            image_height: h,
            x,
            y,
            caption,
            pinned,
        });
        let (id, _) = self.daemon.canvas.upsert(
            &self.daemon,
            self.session_id,
            explicit_id,
            "img",
            spec,
            ttl_ms,
            false,
        )?;
        // Return metadata only — never return file/image bytes to the client.
        let out = json!({
            "supported": true,
            "id": id,
            "width": w,
            "height": h,
            "pinned": pinned,
            "ttl_ms": ttl_ms
        });
        Ok(vec![json!({ "type": "text", "text": out.to_string() })])
    }

    /// `overlay_draw`: draw a click-through point, box, circle, or arrow annotation on screen.
    async fn tool_overlay_draw(&mut self, args: &Value) -> Result<Vec<Value>> {
        use crate::overlay::protocol::{CanvasItemKind, DrawShape, DrawSpec};

        if !self.check_canvas_ready().await? {
            return Ok(vec![json!({
                "type": "text",
                "text": json!({"supported": false}).to_string()
            })]);
        }

        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `kind`"))?;
        let explicit_id = match args.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`id` must be a string"),
        };
        let label = match args.get("label") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let clean = canvas::validate_short_text(s, canvas::MAX_LABEL_CHARS, "label")?;
                (!clean.is_empty()).then_some(clean)
            }
            Some(_) => bail!("`label` must be a string"),
        };
        let color_str = match args.get("color") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`color` must be a string"),
        };
        let rgb = canvas::parse_draw_color(color_str)?;
        let ttl_ms = canvas::parse_ttl_ms(args, canvas::DEFAULT_TTL_MS)?;

        let el_rect = if let Some(el_id) = args
            .get("element_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.check_shown_id(args)?;
            let Some(el) = self.elements.get(el_id) else {
                bail!("Unknown element: `{el_id}` is unknown or stale in this session");
            };
            Some(el.rect)
        } else {
            None
        };

        let shape = match kind {
            "point" => {
                let (x, y) = if let Some(r) = el_rect {
                    (r.x + (r.width as i32) / 2, r.y + (r.height as i32) / 2)
                } else {
                    self.resolve_canvas_point(args, "x", "y")?
                };
                DrawShape::Point { x, y }
            }
            "box" => {
                if let Some(r) = el_rect {
                    DrawShape::Box {
                        x: r.x,
                        y: r.y,
                        width: r.width.clamp(4, 1200),
                        height: r.height.clamp(4, 900),
                    }
                } else {
                    let (x, y) = self.resolve_canvas_point(args, "x", "y")?;
                    let w = args
                        .get("width")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| anyhow!("Missing integer `width` for kind=\"box\""))?;
                    let h = args
                        .get("height")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| anyhow!("Missing integer `height` for kind=\"box\""))?;
                    if w <= 0 || h <= 0 {
                        bail!("`width` and `height` must be positive integers");
                    }
                    let (sw, sh) = if args.get("coord_space").and_then(Value::as_str)
                        == Some("screenshot")
                        && let Some(shot) = self.last_shot
                    {
                        (
                            ((w as f64) * shot.logical_per_px_x).round().max(4.0) as u32,
                            ((h as f64) * shot.logical_per_px_y).round().max(4.0) as u32,
                        )
                    } else {
                        (w as u32, h as u32)
                    };
                    DrawShape::Box {
                        x,
                        y,
                        width: sw.clamp(4, 1200),
                        height: sh.clamp(4, 900),
                    }
                }
            }
            "circle" => {
                let (x, y, default_r) = if let Some(r) = el_rect {
                    (
                        r.x + (r.width as i32) / 2,
                        r.y + (r.height as i32) / 2,
                        (r.width.max(r.height) / 2).clamp(12, 300),
                    )
                } else {
                    let (x, y) = self.resolve_canvas_point(args, "x", "y")?;
                    (x, y, 24)
                };
                let radius = match args.get("radius") {
                    None | Some(Value::Null) => default_r,
                    Some(v) => {
                        let n = v
                            .as_i64()
                            .ok_or_else(|| anyhow!("`radius` must be an integer"))?;
                        if n <= 0 {
                            bail!("`radius` must be positive");
                        }
                        (n as u32).clamp(4, 400)
                    }
                };
                DrawShape::Circle { x, y, radius }
            }
            "arrow" => {
                if let Some(r) = el_rect {
                    let (x2, y2) = (r.x + (r.width as i32) / 2, r.y + (r.height as i32) / 2);
                    let (x1, y1) = if args.get("x1").is_some_and(|v| !v.is_null())
                        && args.get("y1").is_some_and(|v| !v.is_null())
                    {
                        self.resolve_canvas_point(args, "x1", "y1")?
                    } else if args.get("x").is_some_and(|v| !v.is_null())
                        && args.get("y").is_some_and(|v| !v.is_null())
                    {
                        self.resolve_canvas_point(args, "x", "y")?
                    } else {
                        ((x2 - 64).max(0), (y2 - 64).max(0))
                    };
                    DrawShape::Arrow { x1, y1, x2, y2 }
                } else {
                    let (x1, y1) = if args.get("x1").is_some_and(|v| !v.is_null()) {
                        self.resolve_canvas_point(args, "x1", "y1")?
                    } else {
                        self.resolve_canvas_point(args, "x", "y")?
                    };
                    let (x2, y2) = self.resolve_canvas_point(args, "x2", "y2")?;
                    DrawShape::Arrow { x1, y1, x2, y2 }
                }
            }
            other => bail!("Invalid `kind` `{other}`: expected point, box, circle, or arrow"),
        };

        let spec = CanvasItemKind::Draw(DrawSpec { shape, label, rgb });
        let (id, _) = self.daemon.canvas.upsert(
            &self.daemon,
            self.session_id,
            explicit_id,
            "d",
            spec,
            Some(ttl_ms),
            false,
        )?;
        let out = json!({
            "supported": true,
            "id": id,
            "ttl_ms": ttl_ms
        });
        Ok(vec![json!({ "type": "text", "text": out.to_string() })])
    }

    /// `desktop_request_screen`: create, poll, wait for, cancel, update estimate, or end a
    /// screen-access lease or handover.
    async fn tool_request_screen(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
    ) -> Result<Vec<Value>> {
        let wait_ms = match args.get("wait_ms") {
            None | Some(Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| anyhow!("`wait_ms` must be a non-negative integer"))?
                .min(screen_request::MAX_WAIT_MS),
        };

        // Poll / wait / cancel / update estimate / done for an earlier request.
        if let Some(req_id) = args
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let cancel = args.get("cancel").and_then(Value::as_bool).unwrap_or(false);
            let done = args.get("done").and_then(Value::as_bool).unwrap_or(false);
            let est_val = args.get("estimate_s").filter(|v| !v.is_null());
            let snap = if done {
                self.daemon
                    .screen_requests
                    .end_handover(
                        &self.daemon,
                        "agent finished",
                        Some((self.session_id, req_id)),
                        true,
                    )
                    .await?
                    .ok_or_else(|| anyhow!("Unknown screen request: `{req_id}`"))?
            } else if cancel {
                self.daemon
                    .screen_requests
                    .cancel_request(&self.daemon, self.session_id, req_id)?
            } else if let Some(v) = est_val {
                let secs = v
                    .as_f64()
                    .ok_or_else(|| anyhow!("`estimate_s` must be a positive number"))?;
                self.daemon
                    .screen_requests
                    .update_handover_estimate(&self.daemon, self.session_id, req_id, secs)
                    .await?
            } else {
                self.daemon
                    .screen_requests
                    .poll_or_wait(&self.daemon, self.session_id, req_id, wait_ms)
                    .await?
            };
            let text = serde_json::to_string(&snap.to_json_value())?;
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }

        // Create a new request: enforce writable guards first.
        self.daemon
            .require_writable("desktop_request_screen")
            .await?;

        let mode = match args.get("mode") {
            None | Some(Value::Null) => activity::PromptKind::Steps,
            Some(Value::String(s)) if s == "steps" => activity::PromptKind::Steps,
            Some(Value::String(s)) if s == "handover" => activity::PromptKind::Handover,
            Some(_) => bail!("`mode` must be \"steps\" or \"handover\""),
        };

        let window_spec = args
            .get("window_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "Missing required string `window_id` (or pass `request_id` to poll/update/end)"
                )
            })?;
        let raw_reason = args
            .get("reason")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `reason`"))?;
        let reason = screen_request::sanitize_reason(raw_reason);
        if reason.is_empty() {
            bail!("`reason` must not be empty");
        }

        let estimate_s = match args.get("estimate_s") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let secs = v
                    .as_f64()
                    .ok_or_else(|| anyhow!("`estimate_s` must be a positive number"))?;
                if !secs.is_finite()
                    || secs <= 0.0
                    || secs > screen_request::MAX_HANDOVER_ESTIMATE_S as f64
                {
                    bail!(
                        "`estimate_s` must be between 1 and {} seconds",
                        screen_request::MAX_HANDOVER_ESTIMATE_S
                    );
                }
                Some(secs.ceil().max(1.0) as u64)
            }
        };

        if mode == activity::PromptKind::Handover {
            if estimate_s.is_none() {
                bail!(
                    "Missing required `estimate_s` for handover (seconds, 1-{})",
                    screen_request::MAX_HANDOVER_ESTIMATE_S
                );
            }
            if args.get("steps").is_some_and(|v| !v.is_null()) {
                bail!("`steps` is not allowed with `mode: \"handover\"`");
            }
        }

        let deadline = match args.get("deadline_s") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let secs = v
                    .as_f64()
                    .ok_or_else(|| anyhow!("`deadline_s` must be a positive number"))?;
                if !secs.is_finite() || secs <= 0.0 || secs > 3600.0 {
                    bail!("`deadline_s` must be between 0 and 3600 seconds");
                }
                Some(Duration::from_secs_f64(secs))
            }
        };

        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.daemon.backend.list_windows().await?;
                &owned
            }
        };
        let matched = windows_matching(windows, window_spec);
        let win = matched
            .first()
            .copied()
            .ok_or_else(|| anyhow!("No mapped window matched `{window_spec}`"))?
            .clone();

        // Enforce `--allow-workspace` on the requested window.
        let allowed = self.daemon.allowed_workspaces();
        if !allowed.is_empty() && !allowed.contains(&win.workspace) {
            bail!(
                "Input blocked: window `{}` is on workspace {} (allowed: {})",
                win.class,
                win.workspace,
                allowed_list(&allowed)
            );
        }

        let mut confirm_gated = false;
        let steps = if mode == activity::PromptKind::Handover {
            Vec::new()
        } else {
            let steps_val = args
                .get("steps")
                .ok_or_else(|| anyhow!("Missing required array `steps`"))?;

            // The window must be on a hidden workspace; if it's already visible, just act directly,
            // unless a step is a click `--confirm-before` refuses: then the request is the approval.
            if let Some(arr) = steps_val.as_array() {
                for step in arr {
                    let (Some(tool), Some(args)) =
                        (step.get("tool").and_then(Value::as_str), step.get("args"))
                    else {
                        continue;
                    };
                    let tool = if tool.starts_with("desktop_") {
                        tool.to_string()
                    } else {
                        format!("desktop_{tool}")
                    };
                    if self
                        .check_confirm_gate(&tool, args, None)
                        .await
                        .is_err_and(|e| e.to_string().contains("needs the user's approval"))
                    {
                        confirm_gated = true;
                        break;
                    }
                }
            }
            if !confirm_gated
                && let Ok(Some(visible)) = self.daemon.backend.visible_workspaces().await
                && visible.contains(&win.workspace)
            {
                bail!(
                    "Window `{}` is already on visible workspace {}; act directly instead of calling desktop_request_screen",
                    win.class,
                    win.workspace
                );
            }
            screen_request::validate_steps(steps_val, &win, windows, self)?
        };

        let seed = screen_request::SessionSeed {
            session_id: self.session_id,
            client_name: self.client_name.clone(),
            elements: if self.window_key.as_deref() == Some(win.id.as_str()) {
                self.elements.clone()
            } else {
                ElementMap::default()
            },
            shown_ids: self.shown_ids.clone(),
            last_shot: self.last_shot,
            window_id: win.id.clone(),
            window_class: win.class.clone(),
            window_title: win.title.clone(),
            window_workspace: win.workspace.clone(),
            window_pid: win.pid,
        };

        let created = self.daemon.screen_requests.create_request(
            &self.daemon,
            seed,
            reason,
            mode,
            estimate_s,
            steps,
            deadline,
            confirm_gated,
        );
        let snap = if wait_ms > 0 {
            self.daemon
                .screen_requests
                .poll_or_wait(&self.daemon, self.session_id, &created.request_id, wait_ms)
                .await?
        } else {
            created
        };
        let text = serde_json::to_string(&snap.to_json_value())?;
        Ok(vec![json!({ "type": "text", "text": text })])
    }

    async fn tool_focus(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        if let Some(id) = args.get("element_id").and_then(Value::as_str) {
            if args.get("window_id").is_some_and(|v| !v.is_null()) {
                bail!("Give either `window_id` or `element_id`/`target`, not both");
            }
            let mode = parse_pointer(args)?;
            let el = self.element_for(id)?;
            self.check_target_window(prefetched).await?;
            let mut note = String::new();
            if mode != InputMode::Real {
                let grabbed = if el.bus.is_empty() {
                    Err("element has no AT-SPI identity".to_string())
                } else {
                    self.daemon.try_grab_focus(&el.bus, &el.path).await
                };
                match grabbed {
                    Ok(()) => {
                        return Ok(vec![json!({
                            "type": "text",
                            "text": format!("Focused `{}` via AT-SPI GrabFocus", el.name)
                        })]);
                    }
                    Err(m) if mode == InputMode::Background => bail!(
                        "pointer:false refused: {m}. Needs real input (on a hidden workspace: `desktop_request_screen` with steps for a click or two, or `mode: \"handover\"` with `reason` and `estimate_s` if more steps will need it)"
                    ),
                    Err(m) => {
                        let focused = self.focus_for_real_input(Some(&m), input).await?;
                        note = auto_note(&m, &focused);
                    }
                }
            }
            // Windows listed before a wait for exclusive access are stale.
            let prefetched = prefetched.filter(|_| !input.switched());
            if el.offscreen {
                bail!("{}", offscreen_no_click(&el.name));
            }
            self.check_confirm_gate_element("desktop_focus", args, &el.name)?;
            let (x, y) = el.rect.center();
            self.check_handover_point(x, y, prefetched).await?;
            self.daemon.check_point_workspace(x, y, prefetched).await?;
            input
                .state()?
                .press(&self.daemon, self.in_screen_lease, x, y, MouseButton::Left)
                .await?;
            input.state()?.record_pointer(&self.daemon, x, y);
            self.remember_focus_after_click().await;
            return Ok(vec![json!({
                "type": "text",
                "text": format!("Focused `{}` by clicking at ({x}, {y}){note}", el.name)
            })]);
        }
        let window_id = args
            .get("window_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow!("Missing required string `window_id` (or `element_id`/`target`)")
            })?;
        let allowed = self.daemon.allowed_workspaces();
        // When `--allow-workspace` is active, re-check `focus_block_reason` (defense in depth)
        // and resolve the selector to a concrete matched window ID so Hyprland regex characters
        // (like `.`) cannot redirect focus to a disallowed workspace.
        let resolved_target = if !allowed.is_empty() {
            let owned;
            let windows = match prefetched {
                Some(ws) => ws,
                None => {
                    owned = self.daemon.backend.list_windows().await?;
                    &owned
                }
            };
            if let Some(reason) = focus_block_reason(&allowed, windows, window_id) {
                bail!("{reason}");
            }
            windows_matching(windows, window_id)
                .into_iter()
                .find(|w| allowed.contains(&w.workspace))
                .map(|w| w.id.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "Input blocked: Focus blocked: no window matches `{window_id}` (allowed: {})",
                        allowed_list(&allowed)
                    )
                })?
        } else {
            // Same selectors as desktop_snapshot: an ID, or a class/title substring.
            let owned;
            let windows = match prefetched {
                Some(ws) => ws,
                None => {
                    owned = self.daemon.backend.list_windows().await?;
                    &owned
                }
            };
            windows_matching(windows, window_id)
                .first()
                .map(|w| w.id.clone())
                .ok_or_else(|| anyhow!("No mapped window matched `{window_id}`"))?
        };

        // Focusing the window that was just snapshotted changes nothing about its elements or its
        // screenshot transform, so keep both (`coord_space:"screenshot"` keeps working).
        let same_window = match prefetched {
            Some(ws) => pick_window(ws, Some(&resolved_target)).ok().flatten(),
            None => pick_window(
                &self.daemon.backend.list_windows().await?,
                Some(&resolved_target),
            )
            .ok()
            .flatten(),
        }
        .is_some_and(|w| self.window_key.as_deref() == Some(w.id.as_str()));
        self.daemon.backend.focus_window(&resolved_target).await?;
        self.key_window = Some(resolved_target.clone());
        if same_window {
            return Ok(vec![json!({
                "type": "text",
                "text": format!("Focused window {window_id}")
            })]);
        }
        self.forget_window();
        Ok(vec![json!({
            "type": "text",
            "text": format!("Focused window {window_id}")
        })])
    }

    async fn tool_snapshot(
        &mut self,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
    ) -> Result<Vec<Value>> {
        if let Some(query) = search::query_of(args)? {
            return self.tool_search(args, query, prefetched_windows).await;
        }
        let window_arg = args.get("window_id").and_then(Value::as_str);
        let vision = self.daemon.vision_only();
        if let Some(at) = self.input_at
            && (vision || args.get("include_screenshot").and_then(Value::as_bool) == Some(true))
        {
            tokio::time::sleep(SCREENSHOT_SETTLE.saturating_sub(at.elapsed())).await;
        }
        let include_screenshot = vision
            || args
                .get("include_screenshot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let annotate_som = args
            .get("annotate_som")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_width = args
            .get("max_width")
            .and_then(Value::as_u64)
            .map(|v| v.min(3840) as u32)
            .unwrap_or(DEFAULT_MAX_WIDTH);
        let format = args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("jpeg")
            .to_ascii_lowercase();
        if !matches!(format.as_str(), "jpeg" | "png" | "verbose") {
            bail!("Invalid format `{format}` (use \"jpeg\" or \"png\")");
        }
        let verbose = args.get("text_format").and_then(Value::as_str) == Some("verbose")
            || format == "verbose";
        let coords = args
            .get("coords")
            .and_then(Value::as_bool)
            .unwrap_or(include_screenshot);
        let quality = args
            .get("quality")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(30, 95) as u8)
            .unwrap_or(DEFAULT_JPEG_QUALITY);
        let max_elements = args
            .get("max_elements")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(1, 500) as usize)
            .unwrap_or(DEFAULT_MAX_ELEMENTS);

        let mode = SnapMode::parse(args.get("mode").and_then(Value::as_str));
        let opts = ViewOpts {
            verbose,
            coords,
            scope_window: args.get("scope").and_then(Value::as_str) == Some("window"),
            root: args.get("root").and_then(Value::as_str).map(str::to_string),
            filter_role: args
                .pointer("/filter/role")
                .and_then(Value::as_str)
                .map(str::to_string),
            filter_name: args
                .pointer("/filter/name")
                .and_then(Value::as_str)
                .map(str::to_string),
            interactive_only: args
                .get("interactive_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            denoise: args.get("denoise").and_then(Value::as_bool).unwrap_or(true),
            max_tokens: args
                .get("max_tokens")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_MAX_TOKENS, |v| v.min(100_000) as usize),
        };

        let cached_entry = self.daemon.peek_cached_bounds().await;
        // Refresh desktop bounds only on cold start, explicit screenshot, or after TTL expiry
        // (avoids unnecessary portal screenshots / swaymsg spawns on every `observe` diff).
        let need_bounds = cached_entry.is_none()
            || include_screenshot
            || cached_entry.is_none_or(|(_, t)| t.elapsed() >= BOUNDS_CACHE_TTL);

        let (windows, bounds_res) = match (prefetched_windows, need_bounds) {
            (Some(ws), true) => (ws, Some(self.daemon.backend.desktop_bounds().await)),
            (Some(ws), false) => (ws, None),
            (None, true) => {
                let (w, b) = tokio::join!(
                    self.daemon.backend.list_windows(),
                    self.daemon.backend.desktop_bounds()
                );
                (w?, Some(b))
            }
            (None, false) => (self.daemon.backend.list_windows().await?, None),
        };

        let mut cached_bounds = cached_entry.map(|(b, _)| b);
        if let Some(Ok(new_bounds)) = bounds_res {
            self.daemon.store_bounds(new_bounds).await;
            cached_bounds = Some(new_bounds);
        }

        let target_window = pick_window(&windows, window_arg)?;

        // Intersect window capture region with desktop_bounds so off-screen windows don't stretch transforms.
        let capture_region = target_window.as_ref().map(|w| {
            cached_bounds
                .and_then(|b| w.rect.intersect(b))
                .unwrap_or(w.rect)
        });
        let logical_region = capture_region.or(cached_bounds);

        // A window on a hidden workspace isn't what the screen shows at its rect: keep the tree,
        // omit the screenshot.
        let shot_block = match (&target_window, include_screenshot) {
            (Some(w), true) => {
                let visible = self
                    .daemon
                    .backend
                    .visible_workspaces()
                    .await
                    .ok()
                    .flatten();
                offscreen_reason(w, visible.as_deref())
            }
            _ => None,
        };
        let include_screenshot = include_screenshot && shot_block.is_none();
        if include_screenshot && let Some(w) = &target_window {
            self.show_for_picture(w).await;
        }

        // Looking for a text: search what is scrolled out of view as well, as name targets do.
        let deep = opts.filter_name.is_some();
        let max_elements = if deep {
            max_elements.max(targets::WALK_MAX_ELEMENTS)
        } else {
            max_elements
        };
        let t0 = Instant::now();
        #[cfg(test)]
        let fake_walk = self.daemon.pop_fake_walk();
        #[cfg(not(test))]
        let fake_walk: Option<ElementMap> = None;
        // `--vision-only`: no accessibility tree at all, only the screenshot.
        let fake_walk = if vision {
            Some(ElementMap::default())
        } else {
            fake_walk
        };

        let (snap, captured_img) = if let Some(elements) = fake_walk {
            let img = if include_screenshot {
                Some(self.daemon.backend.capture_screen(capture_region).await?)
            } else {
                None
            };
            let snap = SnapshotResult {
                matched_app: Some("fake".to_string()),
                visited_nodes: elements.len(),
                elements,
                page_nodes: None,
                offscreen_page_nodes: 0,
                page_build_ms: None,
                incomplete: None,
            };
            (snap, img)
        } else {
            // Overlap AT-SPI2 walk and native screen capture concurrently when `include_screenshot` is true.
            // Note: native `grim` (~48 ms) + fast in-process bilinear RGB downscale (~4 ms) is ~3x faster
            // than `grim -s <scale>` (~184 ms due to single-threaded pixman resampling inside grim).
            let a11y_client = self.daemon.ensure_a11y().await?;
            let snap_profile_key = self.profile_key_for_window(target_window.as_ref());
            let learned_page_wait = snap_profile_key
                .as_deref()
                .and_then(|k| self.daemon.profiles.page_build_ms(k))
                .map(|ms| Duration::from_millis(ms.saturating_add(400).clamp(600, 3000)));
            let (snap_res, captured_img) = if include_screenshot {
                let (s, c) = tokio::join!(
                    a11y_client.snapshot_window_with_page_wait(
                        target_window.as_ref(),
                        &windows,
                        max_elements,
                        DEFAULT_MAX_DEPTH,
                        deep,
                        learned_page_wait,
                    ),
                    self.daemon.backend.capture_screen(capture_region),
                );
                (s, Some(c?))
            } else {
                (
                    a11y_client
                        .snapshot_window_with_page_wait(
                            target_window.as_ref(),
                            &windows,
                            max_elements,
                            DEFAULT_MAX_DEPTH,
                            deep,
                            learned_page_wait,
                        )
                        .await,
                    None,
                )
            };

            let snap = match snap_res {
                Ok(s) => s,
                Err(_) => {
                    // Self-healing reconnect once on D-Bus transport error.
                    self.daemon.invalidate_a11y().await;
                    let a11y = self.daemon.ensure_a11y().await?;
                    a11y.snapshot_window_with_page_wait(
                        target_window.as_ref(),
                        &windows,
                        max_elements,
                        DEFAULT_MAX_DEPTH,
                        deep,
                        learned_page_wait,
                    )
                    .await?
                }
            };
            if let (Some(pkey), Some(ms)) = (snap_profile_key, snap.page_build_ms) {
                self.daemon.profiles.record_page_build_ms(&pkey, ms);
            }
            (snap, captured_img)
        };
        let walk_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // No usable tree (Zed, games, canvases, Electron without the flag): label what the picture
        // shows, and attach it in this same call instead of making the agent ask again, unless it
        // chose `include_screenshot` itself. Only for a window on a visible workspace.
        let mut captured_img = captured_img;
        let mut auto_shot = false;
        let mut opts = opts;
        let mut elements = snap.elements;
        let mut labelled: Option<(usize, Option<String>)> = None;
        if !vision
            && let Some(w) = target_window.as_ref()
            && let Some(l) = self
                .labels_if_blind(w, &elements, snap.page_nodes, captured_img.as_ref())
                .await
        {
            if captured_img.is_none() && args.get("include_screenshot").is_none() {
                captured_img = l.picture;
                auto_shot = captured_img.is_some();
            }
            if !l.labels.is_empty() {
                // Icons have no name: their place is what tells them apart in the text.
                opts.coords = true;
            }
            labelled = Some((l.labels.len(), l.no_text));
            elements = elements.with_labels(l.labels);
        }
        let opts = opts;

        // Build candidate IDs & view BEFORE committing session state so errors never corrupt cache.
        let key = target_window
            .as_ref()
            .map_or_else(|| "all".to_string(), |w| w.id.clone());
        let window_changed = self.window_key.as_deref() != Some(key.as_str());
        let mut next_ids = if window_changed {
            IdRegistry::default()
        } else {
            self.ids.clone()
        };
        let ids_reset = next_ids.assign(&mut elements);
        elements.set_read_at(window::app_rects(&windows, target_window.as_ref()));
        let view = elements.view(&opts)?;

        // Commit validated state now that both capture and view succeeded.
        if window_changed {
            self.last_shot = None;
            self.last_frame_hash = None;
        }
        if ids_reset {
            self.prev_view = None;
        }
        if window_changed || ids_reset {
            self.shown_ids.clear();
        }
        self.window_key = Some(key.clone());
        self.window_class = target_window.as_ref().map(|w| w.class.clone());
        self.ids = next_ids;
        self.elements = elements;
        self.last_read = Some(search::LastRead::new(
            target_window.as_ref(),
            snap.page_nodes,
            snap.incomplete,
            (!deep).then_some(snap.offscreen_page_nodes),
        ));
        self.last_window_arg = match window_arg {
            Some("all") => None,
            other => other.map(str::to_string),
        };

        let win_desc = match &target_window {
            Some(w) => format!(
                "[{}] {} ({}, rect={},{} {}x{})",
                w.class, w.title, w.id, w.rect.x, w.rect.y, w.rect.width, w.rect.height
            ),
            None => "all registered apps".to_string(),
        };

        let mut screenshot_note = shot_block
            .map(|r| format!(" | screenshot omitted: {r}"))
            .unwrap_or_default();
        let mut image_block = None;

        if let Some(img) = captured_img {
            let (orig_w, orig_h) = img.dimensions();
            let logical = logical_region.unwrap_or_else(|| Rect::new(0, 0, orig_w, orig_h));
            let (out_w, out_h) = resized_dims(orig_w, orig_h, max_width);
            let transform = shot_transform(logical, out_w, out_h);
            let (sx, sy) = transform.image_px_per_logical();
            let (off_x, off_y) = (transform.origin_x, transform.origin_y);
            self.last_shot = Some(transform);

            // Annotate ONLY the visible elements in `view` (zero ghost boxes behind modals/filters
            // and zero cloning of full `UiElement`s).
            let som_boxes: Vec<(String, Rect)> = if annotate_som {
                view.element_ids()
                    .into_iter()
                    .filter_map(|id| self.elements.get(id))
                    .filter(|el| !el.offscreen)
                    .map(|el| (el.id.clone(), el.rect))
                    .collect()
            } else {
                Vec::new()
            };
            let use_png = format == "png";

            let encoded = tokio::task::spawn_blocking(
                move || -> Result<(String, &'static str, u32, u32, u64)> {
                    let frame_hash = sampled_frame_hash(&img);
                    let mut img = if (out_w, out_h) != (orig_w, orig_h) {
                        resize_rgb_bilinear(&img, out_w, out_h)
                    } else {
                        img
                    };

                    if !som_boxes.is_empty() {
                        let refs: Vec<(&str, Rect)> =
                            som_boxes.iter().map(|(id, r)| (id.as_str(), *r)).collect();
                        som::annotate_boxes_transformed(&mut img, &refs, off_x, off_y, sx, sy);
                    }

                    let (out_w, out_h) = img.dimensions();
                    let (bytes, mime) = if use_png {
                        (encode_rgb_png(&img)?, "image/png")
                    } else {
                        (encode_rgb_jpeg(&img, quality)?, "image/jpeg")
                    };
                    Ok((BASE64.encode(&bytes), mime, out_w, out_h, frame_hash))
                },
            )
            .await
            .context("Screenshot encode task panicked")??;

            let (b64, mime, out_w, out_h, frame_hash) = encoded;
            let visual_note = match &self.last_frame_hash {
                Some((prev_key, prev_hash)) if prev_key == &key => {
                    if *prev_hash == frame_hash {
                        ", visual=unchanged"
                    } else {
                        ", visual=changed"
                    }
                }
                _ => "",
            };
            self.last_frame_hash = Some((key.clone(), frame_hash));
            screenshot_note = format!(
                " | screenshot={orig_w}x{orig_h}->{out_w}x{out_h} ({mime}, {:.1} KB b64{visual_note}{})",
                (b64.len() as f64) / 1024.0,
                if auto_shot {
                    ", auto: no usable accessibility tree"
                } else {
                    ""
                }
            );
            image_block = Some(json!({
                "type": "image",
                "data": b64,
                "mimeType": mime
            }));
        }

        let omitted = view.omitted;
        let lines = view.lines;
        let nothing_listed = lines.is_empty();
        let scope_key = view.scope_note.clone().unwrap_or_default();
        let (baseline, scope_changed) =
            diff_baseline(self.prev_view.as_ref(), &key, &opts, &scope_key);
        let list = render_snapshot(mode, baseline, &lines, verbose);
        self.prev_view = Some(PrevView {
            window_key: key,
            view_opts: normalized_view_opts(&opts),
            scope_key,
            lines,
        });

        let mut body = String::with_capacity(list.len() + 256);
        if vision {
            // No tree was read: its counters would only say so in a confusing way.
            let _ = write!(body, "Window: {win_desc}{screenshot_note}");
        } else {
            let _ = write!(
                body,
                "Window: {win_desc}\nAT-SPI2: app={} visited={} elements={} walk={walk_ms:.1}ms{screenshot_note}",
                snap.matched_app.as_deref().unwrap_or("(none)"),
                snap.visited_nodes,
                self.elements.len(),
            );
        }
        if let (Some(t), true) = (&self.last_shot, image_block.is_some()) {
            let _ = write!(
                body,
                "\ncoords: screenshot px -> screen = (X0 + x*Sx, Y0 + y*Sy), X0={} Y0={} Sx={:.4} Sy={:.4} (pass coord_space=\"screenshot\" to press/drag/scroll)",
                t.origin_x, t.origin_y, t.logical_per_px_x, t.logical_per_px_y
            );
        }
        body.push_str("\n\n");
        if vision {
            body.push_str(
                "(vision-only mode: no accessibility tree; act at x/y from the screenshot with coord_space:\"screenshot\")\n",
            );
        } else if let Some((n, no_text)) = labelled.filter(|(n, t)| *n > 0 || t.is_some()) {
            body.push_str(&labels_hint(
                n,
                no_text.as_deref(),
                snap.matched_app.is_some(),
                image_block.is_some(),
            ));
        } else if let Some(hint) = sparse_tree_hint(
            self.elements.len(),
            snap.visited_nodes,
            snap.matched_app.is_some(),
            image_block.is_some(),
            target_window.as_ref().map(|w| w.class.as_str()),
        ) {
            let _ = writeln!(body, "({hint})");
        }
        // A name filter has searched those too.
        if snap.offscreen_page_nodes > 0 && !deep {
            let _ = writeln!(
                body,
                "({} more elements are outside the visible area (scrolled out): a `target` name reaches them, with `near` naming text on the same row; they are pressed in the background, without scrolling, and desktop_get_text with a `target` reads them)",
                snap.offscreen_page_nodes
            );
        }
        if snap.page_nodes == Some(0) {
            // An empty tab (new tab, about:blank) has nothing to load: say how to navigate.
            let url_bar =
                self.elements.elements().iter().find(|e| {
                    e.role == "combo box" && e.name.to_lowercase().contains("enter address")
                });
            match url_bar {
                Some(bar)
                    if bar
                        .value
                        .as_deref()
                        .is_none_or(|v| v.is_empty() || v.starts_with("about:")) =>
                {
                    let _ = writeln!(
                        body,
                        "(this tab is empty: desktop_type the address into the address bar ({}) with submit:true; that works in the background)",
                        bar.id
                    );
                }
                _ => body.push_str(
                    "(no web page content found: the page may still be loading; snapshot again in a moment, or wait with desktop_wait_for)\n",
                ),
            }
        }
        if let Some(note) = view.scope_note {
            let _ = writeln!(body, "({note})");
        }
        if ids_reset {
            body.push_str("(id registry reset: full view)\n");
        } else if scope_changed && mode != SnapMode::Full {
            body.push_str("(scope changed: full view)\n");
        }
        if opts.interactive_only {
            body.push_str(&self.hidden_text_note(window_changed || ids_reset));
        } else {
            self.hidden_text = None;
        }
        if (deep || opts.filter_role.is_some()) && nothing_listed {
            let _ = writeln!(
                body,
                "(nothing in this window matches the filter; {} elements were searched. Snapshot without `filter` to see what is there)",
                self.elements.len()
            );
        } else {
            body.push_str(&list);
        }
        if omitted > 0 {
            let _ = writeln!(
                body,
                "… {omitted} more (find one with `query`, or raise max_tokens, or use root/filter)"
            );
        }
        if let Some(limit) = snap.incomplete {
            let _ = writeln!(
                body,
                "(the window may hold more: reading stopped at {limit}; `query` with fresh:true reads further)"
            );
        }

        let mut content = vec![json!({ "type": "text", "text": body })];
        if let Some(img_val) = image_block {
            content.push(img_val);
        }

        Ok(content)
    }

    /// A row that can't be pressed itself usually holds the button that can.
    fn pressable_inside(&self, id: &str, row: &str) -> String {
        let inside = self.elements.view(&ViewOpts {
            root: Some(id.to_string()),
            interactive_only: true,
            ..ViewOpts::default()
        });
        let first = inside
            .ok()
            .and_then(|v| v.element_ids().first().map(|s| s.to_string()))
            .and_then(|i| self.elements.get(&i));
        match first {
            Some(e) if !e.name.is_empty() => format!(
                ". It contains {} {:?}: press that instead, with target {}",
                role_abbrev(&e.role),
                e.name,
                json!({ "name": e.name, "near": row })
            ),
            _ => String::new(),
        }
    }

    /// `interactive_only` views leave text out: say so once, then name the text that is new since the
    /// last such view (the answer to a pressed button is usually a text).
    fn hidden_text_note(&mut self, fresh: bool) -> String {
        let texts: Vec<String> = self
            .elements
            .elements()
            .iter()
            .filter(|e| is_text_role(&e.role) && !e.match_name().trim().is_empty())
            .map(|e| e.match_name().trim().to_string())
            .collect();
        let known = self.hidden_text.take().filter(|_| !fresh);
        let note = match &known {
            None if texts.is_empty() => String::new(),
            None => format!(
                "({} text elements left out by interactive_only; new ones will be named here)\n",
                texts.len()
            ),
            Some(known) => new_texts_note("new text", texts.iter().filter(|t| !known.contains(*t))),
        };
        self.hidden_text = Some(texts.into_iter().collect());
        note
    }

    /// After pressing something that is scrolled out of view: what changed out there, which the
    /// snapshot of the visible part cannot show.
    async fn offscreen_changes(&mut self) -> String {
        let Some((window, before)) = self.offscreen_before.take() else {
            return String::new();
        };
        #[cfg(test)]
        let faked = self.daemon.pop_fake_walk();
        #[cfg(not(test))]
        let faked: Option<ElementMap> = None;
        let after = match faked {
            Some(m) => m,
            None => {
                let Ok(windows) = self.daemon.backend.list_windows().await else {
                    return String::new();
                };
                let Some(w) = windows.iter().find(|w| w.id == window) else {
                    return String::new();
                };
                let Ok(a11y) = self.daemon.ensure_a11y().await else {
                    return String::new();
                };
                match a11y
                    .snapshot_window_opts(
                        Some(w),
                        &windows,
                        targets::WALK_MAX_ELEMENTS,
                        DEFAULT_MAX_DEPTH,
                        true,
                    )
                    .await
                {
                    Ok(s) => s.elements,
                    Err(_) => return String::new(),
                }
            }
        };
        new_texts_note(
            "changed outside the visible area",
            after
                .elements()
                .iter()
                .filter(|e| e.offscreen && !e.match_name().trim().is_empty())
                .filter(|e| {
                    before
                        .get(&(e.bus.clone(), e.path.clone()))
                        .map(String::as_str)
                        != Some(e.match_name())
                })
                .map(|e| e.match_name().trim().to_string())
                .collect::<Vec<_>>()
                .iter(),
        )
    }

    /// Bring `win` to the front of the virtual screen before a picture is taken of it: windows are
    /// stacked there like tabs, and nobody else is using it.
    async fn show_for_picture(&mut self, win: &WindowInfo) {
        if !self.daemon.on_virtual_screen() || win.focused {
            return;
        }
        // A dialog of the same program floats above its window: leave both as they are.
        let windows = self.daemon.backend.list_windows().await.unwrap_or_default();
        if windows
            .iter()
            .any(|w| w.focused && (w.id == win.id || (w.pid.is_some() && w.pid == win.pid)))
        {
            return;
        }
        if self.daemon.backend.focus_window(&win.id).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Labels read from `win`'s pixels, when its accessibility tree gives an agent nothing to work
    /// with and the window can be seen. `picture` is a capture of it, if there already is one.
    pub(super) async fn labels_if_blind(
        &mut self,
        win: &WindowInfo,
        tree: &ElementMap,
        page_nodes: Option<usize>,
        picture: Option<&RgbImage>,
    ) -> Option<BlindLabels> {
        if cfg!(test)
            || (labels::tree_is_usable(tree.elements()) && !page_is_missing(tree, page_nodes))
        {
            return None;
        }
        let visible = self
            .daemon
            .backend
            .visible_workspaces()
            .await
            .ok()
            .flatten();
        if offscreen_reason(win, visible.as_deref()).is_some() {
            return None;
        }
        let bounds = self.daemon.desktop_bounds_cached().await.ok()?;
        let area = win.rect.intersect(bounds)?;
        if picture.is_none() {
            self.show_for_picture(win).await;
        }
        let own = match picture {
            Some(_) => None,
            None => Some(self.daemon.backend.capture_screen(Some(area)).await.ok()?),
        };
        let img = picture.or(own.as_ref())?;
        let hash = full_frame_hash(img);
        let cached = self
            .label_cache
            .as_ref()
            .filter(|(id, h, _)| *id == win.id && *h == hash)
            .map(|(_, _, l)| l.clone());
        let found = match cached {
            Some(l) => l,
            None => {
                let l = labels::label(img, area).await;
                self.label_cache = Some((win.id.clone(), hash, l.clone()));
                l
            }
        };
        Some(BlindLabels {
            labels: labels::without_covered(found.elements, tree.elements()),
            no_text: found.no_text,
            picture: own,
        })
    }

    /// `desktop_launch`: start a program on the virtual screen and wait for its window.
    /// Another window is in use now: stale IDs and coordinates of the previous one must not fire.
    fn forget_window(&mut self) {
        self.elements = ElementMap::default();
        self.ids.reset();
        self.shown_ids.clear();
        self.window_key = None;
        self.window_class = None;
        self.prev_view = None;
        self.last_window_arg = None;
        self.last_shot = None;
        self.last_frame_hash = None;
    }

    async fn tool_launch(&mut self, args: &Value) -> Result<Vec<Value>> {
        let argv = parse_argv(args)?;
        let Some(env) = crate::screen::active() else {
            bail!(
                "Launch blocked: programs can only be started on a virtual screen (`serve --virtual-screen`)"
            );
        };
        let wait = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(10_000)
            .min(60_000);
        let program = &argv[0];
        if crate::screen::find_program(program).is_none() {
            bail!("`{program}` was not found. Nothing was started");
        }
        let before: HashSet<String> = self
            .daemon
            .backend
            .list_windows()
            .await?
            .into_iter()
            .map(|w| w.id)
            .collect();
        let (mut child, log) = env.launch(&argv)?;
        let pid = child.id().unwrap_or(0);
        let start = Instant::now();
        let mut exited: Option<(std::process::ExitStatus, Instant)> = None;
        let window = loop {
            let new = self
                .daemon
                .backend
                .list_windows()
                .await?
                .into_iter()
                .filter(|w| !before.contains(&w.id))
                .max_by_key(|w| w.focused);
            if new.is_some() {
                break new;
            }
            if exited.is_none()
                && let Ok(Some(status)) = child.try_wait()
            {
                if !status.success() {
                    bail!(
                        "`{program}` ended without opening a window ({status}): {}",
                        crate::screen::log_tail(&log)
                    );
                }
                exited = Some((status, Instant::now()));
            }
            // A launcher that hands over to a running instance ends at once: give that a moment.
            if exited.is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(3))
                || start.elapsed() > Duration::from_millis(wait)
            {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        };
        // Reap it whenever it ends.
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let text = match window {
            Some(w) => {
                // Follow-up calls without a window mean the new one.
                self.forget_window();
                self.key_window = Some(w.id.clone());
                format!(
                    "Started `{program}` (pid {pid}) after {} ms: window [{}] {:?} ({})",
                    start.elapsed().as_millis(),
                    w.class,
                    w.title,
                    w.id
                )
            }
            None => {
                let said = crate::screen::log_tail(&log);
                format!(
                    "Started `{program}` (pid {pid}), but no new window appeared within {} ms{}. It may still be loading: desktop_wait_for a window, or desktop_list_windows",
                    start.elapsed().as_millis(),
                    if said.is_empty() {
                        String::new()
                    } else {
                        format!(" (it printed: {said})")
                    }
                )
            }
        };
        Ok(text_content(text))
    }

    async fn tool_zoom(&mut self, args: &Value) -> Result<Vec<Value>> {
        let x = args
            .get("x")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing required integer `x`"))?;
        let y = args
            .get("y")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing required integer `y`"))?;
        let width = args
            .get("width")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing required integer `width`"))?;
        let height = args
            .get("height")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing required integer `height`"))?;
        let coord_space = args.get("coord_space").and_then(Value::as_str);
        let scale = match args.get("scale") {
            None | Some(Value::Null) => 1u32,
            Some(v) => match v.as_u64() {
                Some(s @ 1..=3) => s as u32,
                _ => bail!("Invalid `scale` {v} (must be 1, 2, or 3)"),
            },
        };
        let max_width = args
            .get("max_width")
            .and_then(Value::as_u64)
            .map(|v| v.min(3840) as u32)
            .unwrap_or(0);
        let format = args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("jpeg")
            .to_ascii_lowercase();
        if !matches!(format.as_str(), "jpeg" | "png") {
            bail!("Invalid format `{format}` (use \"jpeg\" or \"png\")");
        }
        let quality = args
            .get("quality")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(30, 95) as u8)
            .unwrap_or(DEFAULT_JPEG_QUALITY);

        let bounds = self.daemon.desktop_bounds_cached().await?;
        let rect = resolve_region_rect(
            x,
            y,
            width,
            height,
            coord_space,
            bounds,
            self.last_shot.as_ref(),
        )?;

        let img = self.daemon.backend.capture_screen(Some(rect)).await?;
        let (orig_w, orig_h) = img.dimensions();
        if orig_w == 0 || orig_h == 0 {
            bail!("Captured zoom image is empty ({orig_w}x{orig_h})");
        }
        let use_png = format == "png";
        let (b64, mime, out_w, out_h) =
            tokio::task::spawn_blocking(move || -> Result<(String, &'static str, u32, u32)> {
                let mut img = if scale > 1 {
                    upscale_rgb_nearest(&img, scale)
                } else {
                    img
                };
                let (cur_w, cur_h) = img.dimensions();
                // Protect against huge upscaled allocations while keeping native resolution up to 3840 px.
                let cap = if max_width > 0 { max_width } else { 3840 };
                let (dst_w, dst_h) = resized_dims(cur_w, cur_h, cap);
                if (dst_w, dst_h) != (cur_w, cur_h) {
                    img = resize_rgb_bilinear(&img, dst_w, dst_h);
                }
                let (out_w, out_h) = img.dimensions();
                let (bytes, mime) = if use_png {
                    (encode_rgb_png(&img)?, "image/png")
                } else {
                    (encode_rgb_jpeg(&img, quality)?, "image/jpeg")
                };
                Ok((BASE64.encode(&bytes), mime, out_w, out_h))
            })
            .await
            .context("Zoom encode task panicked")??;

        let x1 = i64::from(rect.x) + i64::from(rect.width);
        let y1 = i64::from(rect.y) + i64::from(rect.height);
        let header = format!(
            "Zoom: screen={},{} {}x{} (x={}..{}, y={}..{}) | image={orig_w}x{orig_h} scale={scale}x -> {out_w}x{out_h} ({mime}, {:.1} KB b64)\nNote: desktop_zoom does not replace the stored screenshot coord_space.",
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            rect.x,
            x1,
            rect.y,
            y1,
            (b64.len() as f64) / 1024.0
        );
        Ok(vec![
            json!({ "type": "text", "text": header }),
            json!({ "type": "image", "data": b64, "mimeType": mime }),
        ])
    }

    async fn tool_ocr(
        &mut self,
        args: &Value,
        prefetched_windows: Option<Vec<WindowInfo>>,
    ) -> Result<Vec<Value>> {
        let min_conf = match args.get("min_conf") {
            None | Some(Value::Null) => ocr::DEFAULT_MIN_CONF,
            Some(v) => {
                let c = v
                    .as_f64()
                    .ok_or_else(|| anyhow!("`min_conf` must be a number in 0..=100"))?;
                if !c.is_finite() || !(0.0..=100.0).contains(&c) {
                    bail!("Invalid `min_conf` {c} (must be between 0 and 100)");
                }
                c as f32
            }
        };
        let max_tokens = args
            .get("max_tokens")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_MAX_TOKENS, |v| v.min(100_000) as usize);

        let bounds = self.daemon.desktop_bounds_cached().await?;
        let (capture_rect, target_desc) =
            if let Some(region_val) = args.get("region").filter(|v| !v.is_null()) {
                let obj = region_val
                    .as_object()
                    .ok_or_else(|| anyhow!("`region` must be an object {{x, y, width, height}}"))?;
                let x = obj
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("Missing integer `region.x`"))?;
                let y = obj
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("Missing integer `region.y`"))?;
                let width = obj
                    .get("width")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("Missing integer `region.width`"))?;
                let height = obj
                    .get("height")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("Missing integer `region.height`"))?;
                let coord_space = args.get("coord_space").and_then(Value::as_str);
                let rect = resolve_region_rect(
                    x,
                    y,
                    width,
                    height,
                    coord_space,
                    bounds,
                    self.last_shot.as_ref(),
                )?;
                (rect, "region".to_string())
            } else {
                let windows = match prefetched_windows {
                    Some(ws) => ws,
                    None => self.daemon.backend.list_windows().await?,
                };
                let window_arg = args.get("window_id").and_then(Value::as_str);
                let target_window = pick_window(&windows, window_arg)?;
                if let Some(w) = &target_window {
                    let visible = self
                        .daemon
                        .backend
                        .visible_workspaces()
                        .await
                        .ok()
                        .flatten();
                    if let Some(reason) = offscreen_reason(w, visible.as_deref()) {
                        bail!("OCR refused: {reason}");
                    }
                }
                match target_window {
                    Some(w) => {
                        let rect = w.rect.intersect(bounds).ok_or_else(|| {
                            anyhow!(
                                "Window {} ({},{} {}x{}) is outside desktop bounds ({},{} {}x{})",
                                w.class,
                                w.rect.x,
                                w.rect.y,
                                w.rect.width,
                                w.rect.height,
                                bounds.x,
                                bounds.y,
                                bounds.width,
                                bounds.height
                            )
                        })?;
                        (rect, format!("[{}] {}", w.class, w.title))
                    }
                    None => (bounds, "full screen".to_string()),
                }
            };

        let t0 = Instant::now();
        let img = self
            .daemon
            .backend
            .capture_screen(Some(capture_rect))
            .await?;
        let (img_w, img_h) = img.dimensions();
        if img_w == 0 || img_h == 0 {
            bail!("Captured OCR image is empty ({img_w}x{img_h})");
        }
        let capture_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t_ocr = Instant::now();
        #[cfg(test)]
        let tsv = if let Some(fake) = self.daemon.fake_ocr_tsv() {
            fake
        } else {
            ocr::run_tesseract_tsv(&img).await?
        };
        #[cfg(not(test))]
        let tsv = ocr::run_tesseract_tsv(&img).await?;
        let ocr_ms = t_ocr.elapsed().as_secs_f64() * 1000.0;

        let parsed = ocr::parse_tsv(&tsv, min_conf);
        let mapped = ocr::map_lines_to_screen(&parsed, capture_rect, img_w, img_h);
        let (formatted, omitted) = ocr::format_ocr_lines(&mapped, max_tokens);

        let mut body = format!(
            "OCR: {target_desc} | screen={},{} {}x{} | lines={} min_conf={min_conf:.0} capture={capture_ms:.1}ms ocr={ocr_ms:.1}ms (coords are screen px)\n\n",
            capture_rect.x,
            capture_rect.y,
            capture_rect.width,
            capture_rect.height,
            mapped.len(),
        );
        if formatted.is_empty() {
            let _ = writeln!(body, "(no text recognized above min_conf={min_conf:.0})");
        } else {
            body.push_str(&formatted);
            if omitted > 0 {
                let _ = writeln!(
                    body,
                    "… {omitted} more (raise max_tokens or pass a smaller region)"
                );
            }
        }
        Ok(vec![json!({ "type": "text", "text": body })])
    }

    async fn tool_press(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        let button = parse_button(args)?;
        let explicit_action: Option<String> = match args.get("action") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    bail!("`action` must not be empty");
                }
                Some(trimmed.to_string())
            }
            Some(_) => bail!("`action` must be a string"),
        };

        let el_id = args.get("element_id").and_then(Value::as_str);
        if explicit_action.is_some() && el_id.is_none() {
            bail!("`action` requires `element_id` or `target`");
        }

        let mode = parse_pointer(args)?;
        // Auto mode only: why the background attempt failed, and what was done about it.
        let mut auto: Option<String> = None;
        if mode == InputMode::Background && el_id.is_none() {
            bail!("pointer:false requires `element_id` or `target`");
        }
        if let (true, Some(id)) = (mode != InputMode::Real, el_id) {
            let el = self.element_for(id)?;
            self.check_target_window(prefetched).await?;
            if self.opens_hidden_qt_dropdown(&el).await {
                bail!(
                    "`{}` was not opened: this is a Qt dropdown on a hidden workspace, and its list would take the keyboard focus from the user. No input was sent. Choose an option with desktop_type (its text, into the dropdown); if that is refused, it needs real input: do every other step first, then ask with desktop_request_screen",
                    el.name
                );
            }
            if let (true, Some(w)) = (el.offscreen, self.window_key.clone()) {
                self.offscreen_before = Some((
                    w,
                    self.elements
                        .elements()
                        .iter()
                        .map(|e| {
                            let id = (e.bus.clone(), e.path.clone());
                            (id, e.match_name().to_string())
                        })
                        .collect(),
                ));
            }
            let tag = if mode == InputMode::Background {
                "pointer:false"
            } else {
                "background"
            };
            let refusal = if button != MouseButton::Left && explicit_action.is_none() {
                "only the left button maps to an AT-SPI action".to_string()
            } else if is_visual_role(&el.role) {
                "it is a label read from the picture".to_string()
            } else if el.bus.is_empty() {
                "element has no AT-SPI identity".to_string()
            } else {
                let allow_sel = is_selectable_item_role(&el.role);
                // A radio button a background click should select: note whether it already is,
                // to check afterwards that the click took (YouTube's Visibility radios ignore it).
                let watch_radio = el.role == "radio button" && explicit_action.is_none();
                let was_checked = if watch_radio {
                    self.daemon.element_checked(&el.bus, &el.path).await
                } else {
                    None
                };
                let pkey = self.profile_key_from_windows(prefetched);
                let prefer_parent = pkey
                    .as_deref()
                    .and_then(|k| self.daemon.profiles.relative_action_hint(k))
                    == Some(RelativeActionHint::Parent);
                match self
                    .daemon
                    .try_press_atspi(
                        &el.bus,
                        &el.path,
                        explicit_action.as_deref(),
                        allow_sel,
                        false,
                        prefer_parent,
                    )
                    .await
                {
                    Ok(Some(PressViaAtspi::Action(act))) => {
                        if let Some(ref k) = pkey {
                            if act.ends_with("(on parent)") {
                                self.daemon
                                    .profiles
                                    .record_relative_action(k, RelativeActionHint::Parent);
                            } else if act.ends_with("(on child)") {
                                self.daemon
                                    .profiles
                                    .record_relative_action(k, RelativeActionHint::Child);
                            }
                        }
                        // No click instead: the items of a closed list have no real position.
                        if explicit_action.is_none()
                            && let Some(shown) = self.option_not_taken(&el).await
                        {
                            bail!(
                                "`{}` was not chosen: the app accepted the background `{act}`, but the dropdown still shows `{shown}` (Qt5 dropdowns commit only on a real click or Enter). It needs real input: open the dropdown and click the option with pointer:true, or on a hidden workspace ask with desktop_request_screen (those two presses as `steps`, or mode \"handover\" with reason and estimate_s)",
                                el.name
                            );
                        }
                        let took = match was_checked {
                            Some(false) => self.radio_became_checked(&el.bus, &el.path).await,
                            _ => true,
                        };
                        if took {
                            return Ok(vec![json!({
                                "type": "text",
                                "text": format!("Activated `{}` via AT-SPI action `{act}` ({tag})", el.name)
                            })]);
                        }
                        format!(
                            "the page ignored the background `{act}` on radio button `{}`: it is still not selected after 1.5 s (no other input was sent); it needs a real click. On a hidden workspace, ask with desktop_request_screen (one step desktop_press, or mode \"handover\" with reason and estimate_s if more steps will need real input)",
                            el.name
                        )
                    }
                    Ok(Some(PressViaAtspi::Selection)) => {
                        return Ok(vec![json!({
                            "type": "text",
                            "text": format!("Selected `{}` via AT-SPI Selection.SelectChild ({tag})", el.name)
                        })]);
                    }
                    Ok(None) if mode == InputMode::Background => {
                        let actions = match self.daemon.ensure_a11y().await {
                            Ok(a11y) => a11y.list_actions(&el.bus, &el.path).await,
                            Err(_) => Vec::new(),
                        };
                        let names: Vec<&str> = actions
                            .iter()
                            .map(|a| a.trim())
                            .filter(|a| !a.is_empty())
                            .collect();
                        let hint = if names.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " (available actions: {}; pass one as `action` to use it — a menu opened this way by an XWayland app appears on the visible workspace)",
                                names.join(", ")
                            )
                        };
                        bail!(
                            "pointer:false refused: `{}` ({}) has no usable AT-SPI action or Selection parent; no input was sent{hint}. It needs real input (on a hidden workspace: a `desktop_request_screen` step request for a click or two, or `mode: \"handover\"` with `reason` and `estimate_s` if more steps will need it)",
                            el.name,
                            el.role
                        )
                    }
                    Ok(None) => format!("`{}` has no working AT-SPI action", el.name),
                    Err(msg) => msg,
                }
            };
            if mode == InputMode::Background {
                if refusal.contains("handover") {
                    bail!("pointer:false refused: {refusal}");
                }
                bail!(
                    "pointer:false refused: {refusal}. If more steps will need real input on a hidden workspace, ask for a handover: desktop_request_screen with mode \"handover\", reason and estimate_s"
                );
            }
            if explicit_action.is_some() {
                // A named action is never replaced by a click.
                bail!("{refusal}");
            }
            if el.offscreen {
                bail!(
                    "{} ({refusal}){}",
                    offscreen_no_click(&el.name),
                    self.pressable_inside(id, &el.name)
                );
            }
            let focused = self.focus_for_real_input(Some(&refusal), input).await?;
            auto = Some(auto_note(&refusal, &focused));
        }

        // Windows listed before a wait for exclusive access are stale.
        let prefetched = prefetched.filter(|_| !input.switched());
        if let Some(id) = el_id {
            let el = self.element_for(id)?;
            // PROTOCOL §3.1: enforce workspace guard on the element's owning window too, so an
            // element_id (or target with `window`) from a disallowed workspace cannot trigger
            // AT-SPI DoAction / combo selection while an allowed workspace is focused.
            self.check_target_window(prefetched).await?;
            if button == MouseButton::Left
                && explicit_action.is_none()
                && let Some(plan) = menu_item_target(&self.elements, id)
            {
                let (name, bus, path) = plan?;
                if let Ok(a11y) = self.daemon.ensure_a11y().await
                    && let Some(popup) = a11y.combo_popup_info(&bus, &path).await
                {
                    return self
                        .select_combo_item(&popup, &name, &bus, &path, input.state()?)
                        .await;
                }
            }

            // In an approved lease the user allowed a real click (file pickers and other
            // user-activation gated actions ignore AT-SPI actions), and the snapshot was taken
            // while the window was hidden: click where the element is now.
            let (x, y) = if self.in_screen_lease {
                match self.live_center(&el).await {
                    Some(p) => p,
                    None if el.offscreen => bail!("{}", offscreen_no_click(&el.name)),
                    None => el.rect.center(),
                }
            } else {
                if el.offscreen {
                    bail!("{}", offscreen_no_click(&el.name));
                }
                el.rect.center()
            };
            self.check_handover_point(x, y, prefetched).await?;
            self.daemon.check_point_workspace(x, y, prefetched).await?;

            // Text fields get a real click (caret and keyboard focus for the typing that usually
            // follows); their AT-SPI action only focuses them, or does nothing (Electron editors).
            let click_field = explicit_action.is_none() && is_text_field_role(&el.role);
            let handover_real_click = mode == InputMode::Real
                && self
                    .daemon
                    .screen_requests
                    .is_handover_owner(self.session_id);
            if (button == MouseButton::Left || explicit_action.is_some())
                && !el.bus.is_empty()
                && !click_field
                && auto.is_none()
                && !self.in_screen_lease
                && !handover_real_click
            {
                let allow_sel = is_selectable_item_role(&el.role);
                let pkey = self.profile_key_from_windows(prefetched);
                let prefer_parent = pkey
                    .as_deref()
                    .and_then(|k| self.daemon.profiles.relative_action_hint(k))
                    == Some(RelativeActionHint::Parent);
                match self
                    .daemon
                    .try_press_atspi(
                        &el.bus,
                        &el.path,
                        explicit_action.as_deref(),
                        allow_sel,
                        true,
                        prefer_parent,
                    )
                    .await
                {
                    Ok(Some(PressViaAtspi::Action(act_name))) => {
                        if let Some(ref k) = pkey {
                            if act_name.ends_with("(on parent)") {
                                self.daemon
                                    .profiles
                                    .record_relative_action(k, RelativeActionHint::Parent);
                            } else if act_name.ends_with("(on child)") {
                                self.daemon
                                    .profiles
                                    .record_relative_action(k, RelativeActionHint::Child);
                            }
                        }
                        return Ok(vec![json!({
                            "type": "text",
                            "text": format!("Activated `{}` via AT-SPI action `{act_name}`", el.name)
                        })]);
                    }
                    Ok(Some(PressViaAtspi::Selection)) => {
                        return Ok(vec![json!({
                            "type": "text",
                            "text": format!("Selected `{}` via AT-SPI Selection.SelectChild", el.name)
                        })]);
                    }
                    Ok(None) => {}
                    Err(msg) => bail!("{msg}"),
                }
            }

            input
                .state()?
                .press(&self.daemon, self.in_screen_lease, x, y, button)
                .await?;
            input.state()?.record_pointer(&self.daemon, x, y);
            self.remember_focus_after_click().await;
            return Ok(vec![json!({
                "type": "text",
                "text": format!("Clicked {:?} at ({x}, {y}){}", button, auto.unwrap_or_default())
            })]);
        }

        let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
        self.check_handover_point(x, y, prefetched).await?;
        self.daemon.check_point_workspace(x, y, prefetched).await?;
        input
            .state()?
            .press(&self.daemon, self.in_screen_lease, x, y, button)
            .await?;
        input.state()?.record_pointer(&self.daemon, x, y);
        self.remember_focus_after_click().await;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Clicked {:?} at ({x}, {y})", button)
        })])
    }

    /// Pick an item of an open GTK combo-box popup. GTK3 under Wayland reports popup items
    /// relative to the popup surface, whose screen position AT-SPI2 does not expose, so a pointer
    /// click lands outside the popup (dismissing it without selecting). The item's own AT-SPI2
    /// "click" action selects it and closes the popup without any input; only when that is not
    /// available are keys sent (to the focused window, which the workspace guard has already
    /// checked). Either way the combo's value is re-read and a mismatch is an error.
    async fn select_combo_item(
        &mut self,
        popup: &ComboPopup,
        name: &str,
        bus: &str,
        path: &str,
        input: &mut InputState,
    ) -> Result<Vec<Value>> {
        let a11y = self.daemon.ensure_a11y().await?;
        if a11y.is_showing(bus, path).await != Some(true) {
            bail!(
                "Combo popup item `{name}` is no longer showing (popup closed); press the combo box again and re-snapshot"
            );
        }
        let current = a11y.object_name(&popup.combo_bus, &popup.combo_path).await;
        let how = match a11y
            .do_named_or_press_action(bus, path, None, true, false, false)
            .await
        {
            Ok(Some(PressViaAtspi::Action(act))) => format!("AT-SPI action `{act}`"),
            Ok(Some(PressViaAtspi::Selection)) => "AT-SPI Selection.SelectChild".to_string(),
            _ => {
                let keys = combo_key_plan(&popup.names, &current, popup.target);
                for key in &keys {
                    input
                        .hotkey(&self.daemon, self.in_screen_lease, &[(*key).to_string()])
                        .await?;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                format!("keyboard ({})", keys.join(", "))
            }
        };
        // The combo's name follows its active item; give the toolkit a moment to update.
        let a11y = self.daemon.ensure_a11y().await?;
        let mut shown = String::new();
        for _ in 0..8 {
            shown = a11y.object_name(&popup.combo_bus, &popup.combo_path).await;
            if combo_shows(&shown, name) {
                return Ok(vec![json!({
                    "type": "text",
                    "text": format!("Selected combo item `{name}` via {how}; combo now shows `{shown}`")
                })]);
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        bail!(
            "Selected combo item `{name}` via {how}, but the combo shows `{shown}` (was `{current}`); not reporting success"
        )
    }

    async fn tool_double_click(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputState,
    ) -> Result<Vec<Value>> {
        let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
        if args.get("element_id").is_some_and(|v| !v.is_null()) {
            self.check_target_window(prefetched).await?;
        }
        self.check_handover_point(x, y, prefetched).await?;
        self.daemon.check_point_workspace(x, y, prefetched).await?;
        let button = parse_button(args)?;
        input
            .double_click(&self.daemon, self.in_screen_lease, x, y, button)
            .await?;
        input.record_pointer(&self.daemon, x, y);
        Ok(vec![json!({
            "type": "text",
            "text": format!("Double-clicked {:?} at ({x}, {y})", button)
        })])
    }

    async fn tool_long_press(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputState,
    ) -> Result<Vec<Value>> {
        let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
        if args.get("element_id").is_some_and(|v| !v.is_null()) {
            self.check_target_window(prefetched).await?;
        }
        self.check_handover_point(x, y, prefetched).await?;
        self.daemon.check_point_workspace(x, y, prefetched).await?;
        let button = parse_button(args)?;
        let duration_ms = args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(600)
            .clamp(50, 10_000);
        input
            .long_press(
                &self.daemon,
                self.in_screen_lease,
                x,
                y,
                button,
                duration_ms,
            )
            .await?;
        input.record_pointer(&self.daemon, x, y);
        Ok(vec![json!({
            "type": "text",
            "text": format!("Long-pressed {:?} at ({x}, {y}) for {duration_ms}ms", button)
        })])
    }

    async fn tool_drag(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputState,
    ) -> Result<Vec<Value>> {
        let (x1, y1) = self.resolve_target(args, "from_id", "x1", "y1")?;
        let (x2, y2) = self.resolve_target(args, "to_id", "x2", "y2")?;
        if args.get("from_id").is_some_and(|v| !v.is_null())
            || args.get("to_id").is_some_and(|v| !v.is_null())
        {
            self.check_target_window(prefetched).await?;
        }
        self.check_handover_point(x1, y1, prefetched).await?;
        self.check_handover_point(x2, y2, prefetched).await?;
        self.daemon
            .check_point_workspace(x1, y1, prefetched)
            .await?;
        self.daemon
            .check_point_workspace(x2, y2, prefetched)
            .await?;
        let steps = args
            .get("steps")
            .and_then(Value::as_u64)
            .unwrap_or(15)
            .clamp(1, 200) as u32;
        input
            .drag(&self.daemon, self.in_screen_lease, x1, y1, x2, y2, steps)
            .await?;
        input.record_pointer(&self.daemon, x2, y2);
        Ok(vec![json!({
            "type": "text",
            "text": format!("Dragged from ({x1}, {y1}) to ({x2}, {y2}) in {steps} steps")
        })])
    }

    async fn tool_scroll(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputState,
    ) -> Result<Vec<Value>> {
        let has_target = args.get("element_id").is_some_and(|v| !v.is_null())
            || args.get("x").is_some_and(|v| !v.is_null())
            || args.get("y").is_some_and(|v| !v.is_null());
        let pos = if has_target {
            let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
            if args.get("element_id").is_some_and(|v| !v.is_null()) {
                self.check_target_window(prefetched).await?;
            }
            self.check_handover_point(x, y, prefetched).await?;
            self.daemon.check_point_workspace(x, y, prefetched).await?;
            Some((x, y))
        } else {
            // During a handover, unscoped scroll acts at the real cursor position (which the user
            // may have moved outside the handover window). Verify the cursor is inside the
            // handover window, or fail closed if cursor position cannot be queried.
            if !self.in_screen_lease
                && self
                    .daemon
                    .screen_requests
                    .is_handover_owner(self.session_id)
            {
                match self.daemon.backend.cursor_pos().await {
                    Ok(Some((cx, cy))) => {
                        self.check_handover_point(cx, cy, prefetched).await?;
                    }
                    _ => {
                        bail!(
                            "Input blocked: during a handover, pass `x`/`y` or `element_id`/`target` inside the handover window to `desktop_scroll` (cannot verify current cursor position)"
                        );
                    }
                }
            }
            None
        };
        let want_dx = args.get("dx").and_then(Value::as_i64).unwrap_or(0);
        let want_dy = args.get("dy").and_then(Value::as_i64).unwrap_or(-3);
        let dx = want_dx.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES) as i32;
        let dy = want_dy.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES) as i32;
        // Positions before the scroll (the session's last walk of this window), to measure how
        // far the content really moved: a wheel notch scrolls a different distance per app/site.
        let before: Option<(String, HashMap<String, i32>)> =
            self.window_key.clone().and_then(|k| {
                (k != "all").then(|| {
                    let ys = self
                        .elements
                        .elements()
                        .iter()
                        .map(|e| (format!("{}\0{}", e.bus, e.path), e.rect.y))
                        .collect();
                    (k, ys)
                })
            });
        input
            .scroll(&self.daemon, self.in_screen_lease, pos, dx, dy)
            .await?;
        if let Some((x, y)) = pos {
            input.record_pointer(&self.daemon, x, y);
        }
        let mut text = format!(
            "Scrolled {} notch(es) {}",
            dy.abs(),
            if dy > 0 { "up" } else { "down" }
        );
        if dx != 0 {
            let _ = write!(
                text,
                ", {} {}",
                dx.abs(),
                if dx > 0 { "right" } else { "left" }
            );
        }
        if want_dy != i64::from(dy) || want_dx != i64::from(dx) {
            let _ = write!(text, " (capped at {MAX_SCROLL_NOTCHES} notches per call)");
        }
        if let Some((key, ys)) = before
            && dy != 0
            && !ys.is_empty()
        {
            tokio::time::sleep(Duration::from_millis(SCROLL_MEASURE_DELAY_MS)).await;
            if self.fresh_map(Some(&key)).await.is_ok() {
                let after: Vec<(String, i32)> = self
                    .elements
                    .elements()
                    .iter()
                    .map(|e| (format!("{}\0{}", e.bus, e.path), e.rect.y))
                    .collect();
                if let Some(px) = median_scroll_shift_px(&ys, &after)
                    && let Some(pkey) = self.profile_key_from_windows(prefetched)
                {
                    let notches = dy.unsigned_abs().max(1);
                    self.daemon
                        .profiles
                        .record_scroll_px_per_notch(&pkey, (px.unsigned_abs() / notches).max(1));
                }
                let _ = write!(text, "; {}", describe_scroll_shift(&ys, &after));
            }
        }
        Ok(vec![json!({ "type": "text", "text": text })])
    }

    async fn tool_type(
        &mut self,
        args: &Value,
        prefetched: Option<&[WindowInfo]>,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `text`"))?;
        let force_clipboard = args
            .get("use_clipboard")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let restore_clipboard = args
            .get("restore_clipboard")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let paste_override: Option<Vec<String>> = match args.get("paste_keys") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_array()
                    .ok_or_else(|| anyhow!("`paste_keys` must be an array of strings"))?
                    .iter()
                    .map(|k| {
                        k.as_str()
                            .map(ToString::to_string)
                            .ok_or_else(|| anyhow!("All entries in `paste_keys` must be strings"))
                    })
                    .collect::<Result<Vec<_>>>()?,
            ),
        };

        let mode = parse_pointer(args)?;
        let replace = match args.get("replace") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`replace` must be a boolean"),
        };
        let submit = match args.get("submit") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => bail!("`submit` must be a boolean"),
        };
        // An address typed into a browser's address bar to open replaces what is there:
        // inserted at the caret it was appended to the current URL ("…/page.htmlhttps://…").
        let replace = replace
            || (submit
                && args.get("replace").is_none_or(Value::is_null)
                && self.targets_address_bar(args));
        let el_id = args.get("element_id").and_then(Value::as_str);
        if mode == InputMode::Background && el_id.is_none() {
            bail!("pointer:false requires `element_id` or `target`");
        }
        let mut auto_suffix = String::new();
        let mut bg_refusal: Option<String> = None;
        if let (true, Some(id)) = (mode != InputMode::Real, el_id) {
            let el = self.element_for(id)?;
            self.check_target_window(prefetched).await?;
            let mut written = if is_secret_role(&el.role) {
                Err(format!(
                    "`{}` is a password field; the write cannot be verified without reading it",
                    el.name
                ))
            } else if is_visual_role(&el.role) {
                Err("it is a label read from the picture".to_string())
            } else if el.bus.is_empty() {
                Err("element has no AT-SPI identity".to_string())
            } else {
                // Firefox lists address-bar suggestions (what Enter opens) only for input into a
                // focused bar: focus it inside its window first (no real input; works hidden).
                // Firefox lists address-bar suggestions only for a bar focused inside its window:
                // try that (no real input). A hidden, inactive window may refuse it.
                if submit && replace && self.targets_address_bar(args) {
                    let _ = self.daemon.try_grab_focus(&el.bus, &el.path).await;
                }
                self.daemon
                    .try_write_text(&el.bus, &el.path, text, replace)
                    .await
            };
            // A non-editable dropdown (`<select>`): typing its option's name selects it.
            if let Err(why) = &written
                && el.role == "combo box"
            {
                let pkey = self.profile_key_from_windows(prefetched);
                if pkey
                    .as_deref()
                    .is_some_and(|k| self.daemon.profiles.dropdown_needs_real_input(k))
                {
                    let hint = "this app's dropdowns need real input to commit a choice (learned app profile); on a hidden workspace, use `desktop_request_screen` (steps for a click or two, or `mode: \"handover\"` with `reason` and `estimate_s` if more real input is ahead)";
                    written = Err(format!("{why}; as a dropdown: {hint}"));
                } else if !el.bus.is_empty()
                    && let Ok(a11y) = self.daemon.ensure_a11y().await
                {
                    match a11y.select_combo_by_text(&el.bus, &el.path, text).await {
                        Ok(chosen) => {
                            if let Some(ref k) = pkey {
                                self.daemon
                                    .profiles
                                    .record_dropdown_needs_real_input(k, false);
                            }
                            return Ok(vec![json!({
                                "type": "text",
                                "text": format!(
                                    "Selected option `{chosen}` in `{}` via AT-SPI Selection (background)",
                                    el.name
                                )
                            })]);
                        }
                        Err(e) => {
                            if let Some(ref k) = pkey
                                && e.contains("did not take")
                            {
                                self.daemon
                                    .profiles
                                    .record_dropdown_needs_real_input(k, true);
                            }
                            written = Err(format!("{why}; as a dropdown: {e}"));
                        }
                    }
                }
            }
            match written {
                Ok(()) => {
                    let mut msg = format!(
                        "{} {} chars into `{}` via AT-SPI EditableText.{} (no keystrokes, no clipboard)",
                        if replace {
                            "Replaced contents with"
                        } else {
                            "Inserted"
                        },
                        text.chars().count(),
                        el.name,
                        if replace {
                            "SetTextContents"
                        } else {
                            "InsertText"
                        }
                    );
                    if submit {
                        let a11y = self.daemon.ensure_a11y().await?;
                        // Firefox's address bar: open the first suggestion (what Enter does).
                        let url_bar = el.role == "combo box"
                            && el.name.to_lowercase().contains("enter address");
                        let pressed = if url_bar {
                            match a11y.activate_url_suggestion(&el.bus, &el.path, text).await {
                                // Firefox builds its suggestion list on first use and can drop
                                // that first query: write the address again and look once more.
                                Err(_) => {
                                    let _ = self
                                        .daemon
                                        .try_write_text(&el.bus, &el.path, text, true)
                                        .await;
                                    a11y.activate_url_suggestion(&el.bus, &el.path, text).await
                                }
                                ok => ok,
                            }
                        } else {
                            a11y.press_submit_near(&el.bus, &el.path).await
                        };
                        match pressed {
                            Ok(button) => {
                                let _ =
                                    write!(msg, "; submitted by pressing the `{button}` button");
                            }
                            Err(why) if mode == InputMode::Background && url_bar => bail!(
                                "{msg}, but nothing was opened: {why}. A hidden Firefox lists address suggestions only when its address bar already had focus (a new window or an error page). The address is in the bar: open it with desktop_request_screen and one step {{\"tool\":\"desktop_hotkey\",\"args\":{{\"keys\":[\"Return\"]}}}} (or ask for a handover with mode \"handover\", reason and estimate_s if more real input is ahead)"
                            ),
                            Err(why) if mode == InputMode::Background => bail!(
                                "{msg}, but submit failed: {why} (pointer:false cannot press Enter); press the form's button by name, or use desktop_request_screen (steps for a click or two, or mode \"handover\" with reason and estimate_s if more real input is ahead)"
                            ),
                            Err(why) => {
                                let reason = if url_bar {
                                    format!(
                                        "{why}; the address is in the bar: a screen request with one step {{\"tool\":\"desktop_hotkey\",\"args\":{{\"keys\":[\"Return\"]}}}} opens it (or mode \"handover\" with reason and estimate_s if more real input is ahead)"
                                    )
                                } else {
                                    format!("no submit button: {why}")
                                };
                                let focused = self
                                    .focus_for_real_input(Some(&reason), input)
                                    .await
                                    .map_err(|e| anyhow!("{msg}, but submit failed: {e:#}"))?;
                                if !el.bus.is_empty() {
                                    let _ = self.daemon.try_grab_focus(&el.bus, &el.path).await;
                                }
                                input
                                    .state()?
                                    .hotkey(
                                        &self.daemon,
                                        self.in_screen_lease,
                                        &["enter".to_string()],
                                    )
                                    .await?;
                                let how = if focused.is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({focused})")
                                };
                                let _ = write!(msg, "; pressed Return to submit{how}");
                            }
                        }
                    }
                    return Ok(vec![json!({ "type": "text", "text": msg })]);
                }
                Err(m) if mode == InputMode::Background => bail!(
                    "pointer:false refused: {m}. Needs real input (on a hidden workspace: `desktop_request_screen` with steps for a click or two, or `mode: \"handover\"` with `reason` and `estimate_s` if more steps will need it)"
                ),
                Err(m) => {
                    auto_suffix = auto_note(&m, "");
                    bg_refusal = Some(m);
                }
            }
        }
        if let Some(id) = el_id {
            // Real keys: the window must have compositor focus, then the element keyboard focus
            // (AT-SPI GrabFocus, else a pointer click).
            let el = self.element_for(id)?;
            self.check_target_window(prefetched).await?;
            let why = (!auto_suffix.is_empty()).then_some(auto_suffix.clone());
            let focused = self
                .focus_for_real_input(bg_refusal.as_deref(), input)
                .await?;
            // Windows listed before a wait for exclusive access are stale.
            let prefetched = prefetched.filter(|_| !input.switched());
            if !focused.is_empty() {
                auto_suffix = match why {
                    Some(_) => auto_suffix.replacen(')', &format!("; {focused})"), 1),
                    None => format!(" ({focused})"),
                };
            }
            let grabbed =
                !el.bus.is_empty() && self.daemon.try_grab_focus(&el.bus, &el.path).await.is_ok();
            if !grabbed {
                if el.offscreen {
                    bail!("{}", offscreen_no_click(&el.name));
                }
                self.check_confirm_gate_element("desktop_type", args, &el.name)?;
                let (x, y) = el.rect.center();
                self.check_handover_point(x, y, prefetched).await?;
                self.daemon.check_point_workspace(x, y, prefetched).await?;
                input
                    .state()?
                    .press(&self.daemon, self.in_screen_lease, x, y, MouseButton::Left)
                    .await?;
                input.state()?.record_pointer(&self.daemon, x, y);
                self.remember_focus_after_click().await;
            }
        } else {
            self.check_key_focus().await?;
        }
        if replace {
            input
                .state()?
                .hotkey(
                    &self.daemon,
                    self.in_screen_lease,
                    &["ctrl".to_string(), "a".to_string()],
                )
                .await?;
        }

        let use_clipboard = force_clipboard || !is_direct_typeable(text);
        // Focus may have just moved to the element's window: the prefetched list is stale then.
        let focused_win = match prefetched.filter(|_| el_id.is_none()) {
            Some(ws) => ws.iter().find(|w| w.focused).cloned(),
            None => match self.daemon.backend.list_windows().await {
                Ok(ws) => ws.into_iter().find(|w| w.focused),
                Err(_) => None,
            },
        };
        let warning = self.no_editable_focus_warning(focused_win.as_ref()).await;
        let mut content = if use_clipboard {
            let focused_class = focused_win.as_ref().map(|w| w.class.clone());
            let keys = paste_keys_for(focused_class.as_deref(), paste_override);
            // Validate paste keys (and handover shortcut restrictions) BEFORE mutating the
            // user's clipboard.
            for k in &keys {
                parse_key_with_shift(k)?;
            }
            if !self.in_screen_lease
                && let Some(ho) = self.daemon.screen_requests.active_handover()
                && ho.session_id == self.session_id
            {
                check_handover_keys_with_bindings(&keys, &ho.bindings)?;
            }
            let previous = if restore_clipboard {
                clipboard::read_text().await
            } else {
                None
            };
            clipboard::copy_text(text).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let paste_res = input
                .state()?
                .hotkey(&self.daemon, self.in_screen_lease, &keys)
                .await;
            if let Some(prev) = previous {
                if paste_res.is_ok() {
                    // Give the target app time to read the selection before we replace it.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    self.recent_paste_settled = true;
                }
                if let Err(err) = clipboard::copy_text(&prev).await {
                    eprintln!("linux-desktop-mcp: failed to restore clipboard: {err:#}");
                }
            }
            paste_res?;
            vec![json!({
                "type": "text",
                "text": format!("Pasted {} bytes via clipboard + {}", text.len(), keys.join("+"))
            })]
        } else {
            input
                .state()?
                .type_ascii(&self.daemon, self.in_screen_lease, text, 2)
                .await?;
            vec![json!({
                "type": "text",
                "text": format!("Typed {} ASCII chars with {}", text.chars().count(), if self.daemon.on_virtual_screen() { "the virtual keyboard" } else { "/dev/uinput" })
            })]
        };
        if submit {
            input
                .state()?
                .hotkey(&self.daemon, self.in_screen_lease, &["enter".to_string()])
                .await?;
            content.push(json!({ "type": "text", "text": "Pressed Return (submit)" }));
        }
        if !auto_suffix.is_empty() {
            append_text(&mut content, auto_suffix.trim_start());
        }
        if let Some(w) = warning {
            content.push(json!({ "type": "text", "text": w }));
        }
        Ok(content)
    }

    /// Cheap pre-typing check (one AT-SPI2 cache read, no walk): `Some(warning)` when elements
    /// are focused but none can take text, e.g. an infobar swallowed the click that should have
    /// focused the field. Typing still goes ahead, since some apps expose no tree at all.
    async fn no_editable_focus_warning(&self, win: Option<&WindowInfo>) -> Option<String> {
        let win = win?;
        let a11y = self.daemon.ensure_a11y().await.ok()?;
        (a11y.focus_is_editable(win).await == Some(false)).then(|| NO_EDITABLE_FOCUS.to_string())
    }

    async fn tool_hotkey(&mut self, args: &Value, input: &mut InputState) -> Result<Vec<Value>> {
        let keys: Vec<String> = args
            .get("keys")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Missing required string array `keys`"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .ok_or_else(|| anyhow!("All entries in `keys` must be strings"))
            })
            .collect::<Result<Vec<_>>>()?;
        if keys.is_empty() {
            bail!("`keys` must contain at least one key name");
        }
        for k in &keys {
            parse_key_with_shift(k)?;
        }
        if !self.in_screen_lease
            && let Some(ho) = self.daemon.screen_requests.active_handover()
            && ho.session_id == self.session_id
        {
            check_handover_keys_with_bindings(&keys, &ho.bindings)?;
        }
        self.check_key_focus().await?;

        input
            .hotkey(&self.daemon, self.in_screen_lease, &keys)
            .await?;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Pressed hotkey {}", keys.join("+"))
        })])
    }

    async fn tool_get_text(&mut self, args: &Value) -> Result<Vec<Value>> {
        let id = args
            .get("element_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `element_id`"))?;
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map_or(2000, |v| v.clamp(1, 100_000) as usize);
        let el = self.elements.get(id).ok_or_else(|| {
            anyhow!(
                "Unknown element: `{id}` is unknown or stale in this session (run `desktop_snapshot` first)"
            )
        })?;
        if is_secret_role(&el.role) {
            // Never read password field contents, even if the toolkit exposes them unmasked.
            return Ok(vec![json!({
                "type": "text",
                "text": format!("name: {}\n(password field: contents are not read)", el.name),
            })]);
        }
        let (bus, path) = (el.bus.clone(), el.path.clone());
        let a11y = self.daemon.ensure_a11y().await?;
        let text = match a11y.element_text(&bus, &path, max_chars).await {
            Ok(t) => t,
            Err(_) => {
                self.daemon.invalidate_a11y().await;
                let a11y = self.daemon.ensure_a11y().await?;
                a11y.element_text(&bus, &path, max_chars).await?
            }
        };
        Ok(vec![
            json!({ "type": "text", "text": text.format(max_chars) }),
        ])
    }

    /// `desktop_cursor`: compositor cursor position vs. the last position the agent placed the
    /// pointer (PROTOCOL.md §4.1). Read-only: never takes `input_lock`.
    async fn tool_cursor(&self) -> Result<Vec<Value>> {
        let current = self.daemon.backend.cursor_pos().await.ok().flatten();
        let report = cursor_report(current, self.daemon.last_agent_pointer());
        Ok(vec![json!({ "type": "text", "text": report.to_string() })])
    }

    async fn tool_wait(&self, args: &Value) -> Result<Vec<Value>> {
        let ms = args
            .get("ms")
            .and_then(Value::as_u64)
            .unwrap_or(250)
            .clamp(1, 30_000);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Waited {ms}ms")
        })])
    }
}

/// Top-level MCP server façade pairing an [`Arc<SharedDaemon>`] with a default [`ClientSession`]
/// (used for `serve` over stdio and single-session callers). `run_unix_socket` delegates to
/// [`SharedDaemon::run_unix_socket`], spawning a fresh [`ClientSession`] per connection.
pub struct McpServer {
    daemon: Arc<SharedDaemon>,
    session: ClientSession,
}

impl McpServer {
    pub fn new(read_only: bool) -> Result<Self> {
        let daemon = SharedDaemon::new(read_only)?;
        Ok(Self::from_daemon(daemon))
    }

    pub fn from_daemon(daemon: Arc<SharedDaemon>) -> Self {
        let session = ClientSession::new(Arc::clone(&daemon), "stdio");
        Self { daemon, session }
    }

    /// Build a server that only consults the STOP file (no state publishing, no overlay).
    /// Use [`McpServer::enable_activity`] to publish activity for the border overlay.
    pub fn with_backend(backend: Box<dyn CompositorBackend>, read_only: bool) -> Self {
        Self::from_daemon(SharedDaemon::with_backend(backend, read_only))
    }

    pub fn with_state_dir(
        backend: Box<dyn CompositorBackend>,
        read_only: bool,
        state_dir: PathBuf,
    ) -> Self {
        Self::from_daemon(SharedDaemon::with_state_dir(backend, read_only, state_dir))
    }

    pub fn daemon(&self) -> &Arc<SharedDaemon> {
        &self.daemon
    }

    /// Restrict input to windows on these workspaces (`serve --allow-workspace`).
    /// Comma-separated entries (e.g. `"9,10"`) are split automatically. Empty = off.
    pub fn set_allowed_workspaces(&mut self, workspaces: Vec<String>) {
        self.daemon.set_allowed_workspaces(workspaces);
    }

    /// `--vision-only`: screenshots and coordinates only (no accessibility tree).
    pub fn set_vision_only(&mut self, on: bool) {
        self.daemon.set_vision_only(on);
    }

    /// Maximum duration in ms for an approved `desktop_request_screen` lease (clamped 1..=30000).
    pub fn set_lease_max_ms(&mut self, ms: u64) {
        self.daemon.set_lease_max_ms(ms);
    }

    /// `--confirm-before`: clicks on buttons with these labels need the user's approval.
    pub fn set_devtools_ports(&mut self, ports: Vec<u16>) {
        self.daemon.set_devtools_ports(ports);
    }

    pub fn set_confirm_before(&mut self, spec: &str) {
        self.daemon.set_confirm_before(spec);
    }

    /// `--terminals`: the programs `desktop_terminal` may use.
    pub fn set_terminals(&mut self, terminals: terminal::Terminals) {
        self.daemon.set_terminals(terminals);
    }

    /// Enable or disable learned per-app measurement profiles (`--no-profiles`).
    pub fn set_profiles_enabled(&mut self, enabled: bool) {
        self.daemon.set_profiles_enabled(enabled);
    }

    /// Override the session lock guard (used by unit tests to inject a fake lock probe).
    #[cfg(test)]
    pub fn set_lock_guard(&mut self, guard: SessionLockGuard) {
        self.daemon.set_lock_guard(guard);
    }

    /// Publish `state-<pid>.json` so the overlay / `status` can see this process, optionally
    /// auto-spawning the border overlay on first activity. Call inside the tokio runtime.
    pub fn enable_activity(&mut self, spawn_overlay: bool) {
        self.daemon.enable_activity(spawn_overlay);
    }

    /// Remove this process's activity state file (clean shutdown).
    pub fn shutdown(&self) {
        self.daemon.shutdown();
    }

    /// Run the newline-delimited JSON-RPC 2.0 MCP server over `stdin`/`stdout`.
    pub async fn run_stdio(&mut self) -> Result<()> {
        self.session.run_stdio().await
    }

    /// Run the shared daemon over a local UNIX domain socket (`0600`, `SO_PEERCRED`),
    /// spawning one isolated [`ClientSession`] per accepted connection.
    pub async fn run_unix_socket(&mut self, socket_path: &Path) -> Result<()> {
        self.daemon.run_unix_socket(socket_path).await
    }

    /// Process a single JSON-RPC 2.0 request or notification on the default session.
    pub async fn handle_request(&mut self, req: Value) -> Option<Value> {
        self.session.handle_request(req).await
    }
}

/// Roles whose text content must never be read back (password fields).
fn is_secret_role(role: &str) -> bool {
    role == "password text"
}

/// Send a single JSON-RPC tool call to a running `serve --socket` daemon.
pub async fn call_unix_socket(socket_path: &Path, tool_name: &str, args: Value) -> Result<Value> {
    let mut stream = tokio::time::timeout(SOCKET_CLIENT_TIMEOUT, UnixStream::connect(socket_path))
        .await
        .with_context(|| format!("Timed out connecting to daemon socket {}", socket_path.display()))?
        .with_context(|| {
            format!(
                "Failed to connect to daemon socket {} (start it with `linux-desktop-mcp serve --socket {}`)",
                socket_path.display(),
                socket_path.display()
            )
        })?;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": args
        }
    });
    let mut payload = serde_json::to_vec(&req)?;
    payload.push(b'\n');
    stream.write_all(&payload).await?;
    stream.flush().await?;
    stream.shutdown().await.ok();

    let mut reader = BufReader::new(stream);
    let mut buf = Vec::with_capacity(4096);
    let line = tokio::time::timeout(
        SOCKET_CLIENT_TIMEOUT,
        read_bounded_line(&mut reader, &mut buf, MAX_JSON_RPC_LINE_BYTES),
    )
    .await
    .context("Timed out waiting for daemon response")??
    .ok_or_else(|| anyhow!("Daemon closed connection without replying"))?;
    let resp: Value =
        serde_json::from_str(&line).context("Invalid JSON-RPC response from daemon")?;
    Ok(resp)
}

fn parse_observe_mode(args: &Value) -> Result<&str> {
    match args.get("observe") {
        None | Some(Value::Null) => Ok("diff"),
        Some(Value::String(s)) if matches!(s.as_str(), "none" | "diff" | "full") => Ok(s.as_str()),
        Some(other) => {
            bail!("Invalid `observe` mode {other} (use \"none\", \"diff\", or \"full\")")
        }
    }
}

/// Window classes (lowercase) of terminal emulators, which paste with Ctrl+Shift+V.
const TERMINAL_CLASSES: &[&str] = &[
    "kitty",
    "alacritty",
    "foot",
    "wezterm",
    "org.wezfurlong.wezterm",
    "konsole",
    "gnome-terminal",
    "gnome-terminal-server",
    "org.gnome.terminal",
    "org.gnome.ptyxis",
    "xterm",
    "urxvt",
    "st",
    "ghostty",
    "com.mitchellh.ghostty",
    "tilix",
    "terminator",
    "xfce4-terminal",
];

fn is_terminal_class(class: &str) -> bool {
    let c = class.trim().to_ascii_lowercase();
    TERMINAL_CLASSES.contains(&c.as_str())
}

/// Keys used to paste: explicit override, else Ctrl+Shift+V for terminals, else Ctrl+V.
fn paste_keys_for(focused_class: Option<&str>, override_keys: Option<Vec<String>>) -> Vec<String> {
    if let Some(keys) = override_keys.filter(|k| !k.is_empty()) {
        return keys;
    }
    let keys: &[&str] = if focused_class.is_some_and(is_terminal_class) {
        &["ctrl", "shift", "v"]
    } else {
        &["ctrl", "v"]
    };
    keys.iter().map(ToString::to_string).collect()
}

fn is_menu_item_role(role: &str) -> bool {
    matches!(role, "menu item" | "check menu item" | "radio menu item")
}

/// For a menu-item element, its name and AT-SPI2 identity. `Err` if the item is disabled;
/// `None` if `id` is not a menu item. Whether it sits in a combo box popup (and how many `Down`
/// presses reach it) is read live from AT-SPI2 by `A11yClient::combo_popup_info`.
fn menu_item_target(map: &ElementMap, id: &str) -> Option<Result<(String, String, String)>> {
    let el = map.get(id)?;
    if !is_menu_item_role(&el.role) {
        return None;
    }
    if !el.enabled {
        return Some(Err(anyhow!("Menu item `{}` is disabled", el.name)));
    }
    Some(Ok((el.name.clone(), el.bus.clone(), el.path.clone())))
}

/// Whether the combo's accessible name shows the item `want` (case-insensitive, trimmed).
fn combo_shows(shown: &str, want: &str) -> bool {
    shown.trim().eq_ignore_ascii_case(want.trim())
}

/// Keys that move a GTK combo popup's highlight to item `target` and activate it. The popup opens
/// with the combo's current item highlighted, so when that item is known the move is relative
/// (`Down`/`Up` x delta); otherwise `Home` first. Always ends with `Return`.
fn combo_key_plan(names: &[String], current: &str, target: usize) -> Vec<&'static str> {
    let cur = names.iter().position(|n| combo_shows(current, n));
    let mut keys = Vec::new();
    match cur {
        Some(c) if c <= target => keys.extend(std::iter::repeat_n("Down", target - c)),
        Some(c) => keys.extend(std::iter::repeat_n("Up", c - target)),
        None => {
            keys.push("Home");
            keys.extend(std::iter::repeat_n("Down", target));
        }
    }
    keys.push("Return");
    keys
}

fn parse_button(args: &Value) -> Result<MouseButton> {
    match args.get("button") {
        None | Some(Value::Null) => Ok(MouseButton::Left),
        Some(Value::String(b)) => MouseButton::from_str(b),
        Some(other) => {
            bail!("Invalid `button` {other} (expected \"left\", \"right\", or \"middle\")")
        }
    }
}

/// Fast 64-bit FNV-1a sampled frame hash (~30 µs at 1080p) to report `visual=changed|unchanged`
/// on consecutive screenshots of the same window (helpful for zero-AT-SPI2 canvases like Swing).
/// Labels for a window without a usable tree, and the capture they came from if one was made.
pub(super) struct BlindLabels {
    pub labels: Vec<crate::a11y::element_map::UiElement>,
    pub no_text: Option<String>,
    pub picture: Option<RgbImage>,
}

/// A browser window that shows a page whose content is missing from the tree (an empty tab has no
/// content to miss).
fn page_is_missing(tree: &ElementMap, page_nodes: Option<usize>) -> bool {
    page_nodes == Some(0)
        && tree.elements().iter().any(|e| {
            e.role == "combo box"
                && e.name.to_lowercase().contains("enter address")
                && e.value
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && !v.starts_with("about:"))
        })
}

fn full_frame_hash(img: &RgbImage) -> u64 {
    use std::hash::Hasher as _;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write_u32(img.width());
    h.write(img.as_raw());
    h.finish()
}

fn sampled_frame_hash(img: &RgbImage) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for dim in [img.width(), img.height()] {
        for b in dim.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    let raw = img.as_raw();
    let step = (raw.len() / 16_384).max(1);
    let mut i = 0;
    while i < raw.len() {
        h ^= u64::from(raw[i]);
        h = h.wrapping_mul(0x0100_0000_01b3);
        i += step;
    }
    h
}

/// Resolve a `(x, y, width, height)` region in `"screen"` or `"screenshot"` space and clamp it
/// to `bounds`. Returns an error if the region is empty, invalid, or disjoint from `bounds`.
fn resolve_region_rect(
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    coord_space: Option<&str>,
    bounds: Rect,
    last_shot: Option<&ShotTransform>,
) -> Result<Rect> {
    if width <= 0 || height <= 0 {
        bail!("Region `width` and `height` must be positive integers");
    }
    let (rx0, ry0, rx1, ry1) = match coord_space {
        None | Some("screen") => {
            let x1 = x
                .checked_add(width)
                .ok_or_else(|| anyhow!("Region `x + width` overflows i64"))?;
            let y1 = y
                .checked_add(height)
                .ok_or_else(|| anyhow!("Region `y + height` overflows i64"))?;
            (x, y, x1, y1)
        }
        Some("screenshot") => {
            let shot = last_shot.ok_or_else(|| {
                anyhow!(
                    "coord_space=\"screenshot\" requires a prior `desktop_snapshot` with include_screenshot=true"
                )
            })?;
            let sx0 = x.max(0);
            let sy0 = y.max(0);
            let sx1 = x.saturating_add(width).min(i64::from(shot.img_w));
            let sy1 = y.saturating_add(height).min(i64::from(shot.img_h));
            if sx1 <= sx0 || sy1 <= sy0 {
                bail!(
                    "Region ({x},{y} {width}x{height}) is outside last screenshot bounds ({}x{})",
                    shot.img_w,
                    shot.img_h
                );
            }
            let (lx0, ly0) = shot.to_screen(sx0, sy0);
            let (lx1, ly1) = shot.to_screen(sx1, sy1);
            let lw = (i64::from(lx1) - i64::from(lx0)).max(1);
            let lh = (i64::from(ly1) - i64::from(ly0)).max(1);
            (
                i64::from(lx0),
                i64::from(ly0),
                i64::from(lx0) + lw,
                i64::from(ly0) + lh,
            )
        }
        Some(other) => {
            bail!("Invalid coord_space `{other}` (use \"screen\" or \"screenshot\")")
        }
    };

    let bx0 = i64::from(bounds.x);
    let by0 = i64::from(bounds.y);
    let bx1 = bx0 + i64::from(bounds.width);
    let by1 = by0 + i64::from(bounds.height);

    let cx0 = rx0.max(bx0);
    let cy0 = ry0.max(by0);
    let cx1 = rx1.min(bx1);
    let cy1 = ry1.min(by1);
    if cx1 <= cx0 || cy1 <= cy0 {
        bail!(
            "Region ({rx0},{ry0} {}x{}) is outside desktop bounds ({},{} {}x{})",
            rx1 - rx0,
            ry1 - ry0,
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height
        );
    }
    let cx = i32::try_from(cx0).context("Clamped region `x` out of i32 range")?;
    let cy = i32::try_from(cy0).context("Clamped region `y` out of i32 range")?;
    let cw = u32::try_from(cx1 - cx0).context("Clamped region `width` out of u32 range")?;
    let ch = u32::try_from(cy1 - cy0).context("Clamped region `height` out of u32 range")?;
    Ok(Rect::new(cx, cy, cw, ch))
}

/// Fast integer nearest-neighbour upscaler (`scale` in 2..=3) for tiny UI detail.
fn upscale_rgb_nearest(src: &RgbImage, scale: u32) -> RgbImage {
    let (sw, sh) = src.dimensions();
    if scale <= 1 || sw == 0 || sh == 0 {
        return src.clone();
    }
    let scale_u = scale as usize;
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    let dw_u = sw_u * scale_u;
    let dh_u = sh_u * scale_u;
    let src_raw = src.as_raw();
    let src_stride = sw_u * 3;
    let dst_stride = dw_u * 3;
    let mut dst_raw = vec![0u8; dst_stride * dh_u];

    for sy in 0..sh_u {
        let srow = &src_raw[sy * src_stride..(sy + 1) * src_stride];
        let first_dy = sy * scale_u;
        let first_row = &mut dst_raw[first_dy * dst_stride..(first_dy + 1) * dst_stride];
        for sx in 0..sw_u {
            let px = &srow[sx * 3..sx * 3 + 3];
            let base = sx * scale_u * 3;
            for rep in 0..scale_u {
                first_row[base + rep * 3..base + (rep + 1) * 3].copy_from_slice(px);
            }
        }
        let (src_rows, rest) = dst_raw.split_at_mut((first_dy + 1) * dst_stride);
        let template = &src_rows[first_dy * dst_stride..(first_dy + 1) * dst_stride];
        for rep in 1..scale_u {
            let start = (rep - 1) * dst_stride;
            rest[start..start + dst_stride].copy_from_slice(template);
        }
    }

    RgbImage::from_raw(sw * scale, sh * scale, dst_raw).expect("exact upscaled RGB buffer")
}

/// Fast fixed-point (8-bit fractional) bilinear downscaler for 3-channel `RgbImage`.
/// Avoids generic per-pixel floating-point kernel overhead (~3-5 ms for 1920x1080 -> 1280x720)
/// while keeping small UI text and icons crisp.
pub(crate) fn resize_rgb_bilinear(src: &RgbImage, dst_w: u32, dst_h: u32) -> RgbImage {
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 || dst_w == 0 || dst_h == 0 {
        return RgbImage::new(dst_w, dst_h);
    }
    let src_raw = src.as_raw();
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    let dw_u = dst_w as usize;
    let dh_u = dst_h as usize;
    let src_stride = sw_u * 3;

    // Precompute horizontal source indices and 8-bit lerp weights once for all rows.
    let mut x_map: Vec<(usize, usize, u32, u32)> = Vec::with_capacity(dw_u);
    let max_x = sw_u - 1;
    for dx in 0..dw_u {
        let fx = ((dx as f64 + 0.5) * (sw as f64) / (dst_w as f64) - 0.5).clamp(0.0, max_x as f64);
        let x0 = fx.floor() as usize;
        let x1 = (x0 + 1).min(max_x);
        let wx1 = ((fx - x0 as f64) * 256.0).round() as u32;
        let wx0 = 256 - wx1;
        x_map.push((x0 * 3, x1 * 3, wx0, wx1));
    }

    let mut dst_raw = vec![0u8; dw_u * dh_u * 3];
    let max_y = sh_u - 1;
    for (dy, dst_row) in dst_raw.chunks_exact_mut(dw_u * 3).enumerate() {
        let fy = ((dy as f64 + 0.5) * (sh as f64) / (dst_h as f64) - 0.5).clamp(0.0, max_y as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(max_y);
        let wy1 = ((fy - y0 as f64) * 256.0).round() as u32;
        let wy0 = 256 - wy1;

        let row0 = &src_raw[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &src_raw[y1 * src_stride..(y1 + 1) * src_stride];

        for (dx, &(ox0, ox1, wx0, wx1)) in x_map.iter().enumerate() {
            let di = dx * 3;
            for c in 0..3 {
                let top = u32::from(row0[ox0 + c]) * wx0 + u32::from(row0[ox1 + c]) * wx1;
                let bot = u32::from(row1[ox0 + c]) * wx0 + u32::from(row1[ox1 + c]) * wx1;
                dst_row[di + c] = ((top * wy0 + bot * wy1 + 32_768) >> 16) as u8;
            }
        }
    }

    RgbImage::from_raw(dst_w, dst_h, dst_raw).expect("exact dst_w * dst_h * 3 buffer")
}

fn encode_rgb_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let raw = img.as_raw();
    let mut buf = Vec::with_capacity(raw.len() / 16);
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode(
            raw,
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .context("Failed to encode JPEG screenshot")?;
    Ok(buf)
}

fn encode_rgb_png(img: &RgbImage) -> Result<Vec<u8>> {
    let raw = img.as_raw();
    let mut buf = Vec::with_capacity(raw.len() / 6);
    let encoder =
        PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, PngFilterType::Adaptive);
    encoder
        .write_image(
            raw,
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .context("Failed to encode PNG screenshot")?;
    Ok(buf)
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// Write a single JSON-RPC line reusing `buf`. Returns `Ok(false)` on clean `BrokenPipe`.
async fn write_json_line_buf<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    val: &Value,
    buf: &mut Vec<u8>,
) -> Result<bool> {
    buf.clear();
    serde_json::to_writer(&mut *buf, val)?;
    buf.push(b'\n');
    let res = match writer.write_all(buf).await {
        Ok(()) => writer.flush().await,
        Err(e) => Err(e),
    };
    if buf.capacity() > 1024 * 1024 {
        buf.clear();
        buf.shrink_to(4096);
    }
    match res {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn parse_event_topics(params: &Value) -> std::result::Result<Vec<String>, &'static str> {
    let Some(obj) = params.as_object() else {
        return Err("Invalid params: expected object with `topics` array");
    };
    let Some(arr) = obj.get("topics").and_then(Value::as_array) else {
        return Err("Invalid params: missing array `topics`");
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("Invalid params: every entry in `topics` must be a string");
        };
        out.push(s.to_string());
    }
    Ok(out)
}

async fn run_session_writer<W: AsyncWriteExt + Unpin>(
    mut writer: W,
    mut resp_rx: tokio::sync::mpsc::Receiver<Value>,
    event_ch: Option<Arc<events::SessionEventChannel>>,
) {
    let mut out_buf = Vec::with_capacity(4096);
    let mut events_open = event_ch.is_some();

    loop {
        if events_open {
            let ch = event_ch
                .as_ref()
                .expect("events_open is only true when event_ch is Some");
            tokio::select! {
                biased;
                resp = resp_rx.recv() => {
                    match resp {
                        Some(v) => {
                            if !matches!(write_json_line_buf(&mut writer, &v, &mut out_buf).await, Ok(true)) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                ev = ch.next() => {
                    match ev {
                        Some(v) => {
                            if !matches!(write_json_line_buf(&mut writer, &v, &mut out_buf).await, Ok(true)) {
                                break;
                            }
                        }
                        None => {
                            events_open = false;
                        }
                    }
                }
            }
        } else {
            match resp_rx.recv().await {
                Some(v) => {
                    if !matches!(
                        write_json_line_buf(&mut writer, &v, &mut out_buf).await,
                        Ok(true)
                    ) {
                        break;
                    }
                }
                None => break,
            }
        }
    }
}

/// A tight crop around a click point, made legible for one-line OCR: grey, 3x Lanczos, and a
/// 20 px border in the crop's corner colour (tesseract misreads text that touches the edge).
#[cfg_attr(test, allow(dead_code))]
fn ocr_point_pass(img: &image::RgbImage) -> image::RgbImage {
    let gray = image::imageops::grayscale(img);
    let big = image::imageops::resize(
        &gray,
        gray.width() * 3,
        gray.height() * 3,
        image::imageops::FilterType::Lanczos3,
    );
    let bg = big.get_pixel(0, 0).0[0];
    let pad = 20;
    image::RgbImage::from_fn(big.width() + 2 * pad, big.height() + 2 * pad, |px, py| {
        let v = if px < pad || py < pad || px >= big.width() + pad || py >= big.height() + pad {
            bg
        } else {
            big.get_pixel(px - pad, py - pad).0[0]
        };
        image::Rgb([v, v, v])
    })
}

/// A 3x enlarged black-on-white copy of `img` for OCR: pixels brighter than the threshold (light
/// text) become black, the rest white.
#[cfg_attr(test, allow(dead_code))]
fn ocr_contrast_pass(img: &image::RgbImage) -> image::RgbImage {
    let gray = image::imageops::grayscale(img);
    let big = image::imageops::resize(
        &gray,
        gray.width() * 3,
        gray.height() * 3,
        image::imageops::FilterType::Lanczos3,
    );
    image::RgbImage::from_fn(big.width(), big.height(), |px, py| {
        let v = if big.get_pixel(px, py).0[0] > 160 {
            0
        } else {
            255
        };
        image::Rgb([v, v, v])
    })
}

/// The 320x48 OCR box around `(x, y)`, shifted (not cropped) to stay inside `bounds`. A box
/// hanging off the screen edge comes back cropped from the capture, which skews the mapping of
/// OCR boxes to screen points: a Save button at the right edge was not recognised under the click.
fn ocr_box(x: i32, y: i32, bounds: Rect) -> Rect {
    let w = 320.min(bounds.width as i32).max(1);
    let h = 48.min(bounds.height as i32).max(1);
    let max_x = bounds.x + bounds.width as i32 - w;
    let max_y = bounds.y + bounds.height as i32 - h;
    let bx = (x - w / 2).clamp(bounds.x, max_x.max(bounds.x));
    let by = (y - h / 2).clamp(bounds.y, max_y.max(bounds.y));
    Rect::new(bx, by, w as u32, h as u32)
}

/// The gated label `text` matches, if any: `text`'s words contain the label's words in sequence
/// (case-insensitive), so "Save" matches "Save" and "SAVE" but not "Saved" or "Unsaved".
fn confirm_gate_match<'a>(labels: &'a [String], text: &str) -> Option<&'a str> {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let tw = words(text);
    labels.iter().map(String::as_str).find(|label| {
        let lw = words(label);
        !lw.is_empty() && tw.windows(lw.len()).any(|win| win == lw.as_slice())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a11y::element_map::UiElement;
    use crate::types::WindowInfo;
    use async_trait::async_trait;

    #[test]
    fn combo_key_plan_is_relative_to_the_highlighted_item() {
        let names: Vec<String> = ["A", "B", "C", "D"].map(String::from).to_vec();
        // Highlight starts on the current item: move relative to it.
        assert_eq!(combo_key_plan(&names, "B", 3), ["Down", "Down", "Return"]);
        assert_eq!(combo_key_plan(&names, "D", 0), ["Up", "Up", "Up", "Return"]);
        assert_eq!(combo_key_plan(&names, "C", 2), ["Return"]);
        // Unknown current value: fall back to Home + Down x n.
        assert_eq!(
            combo_key_plan(&names, "?", 2),
            ["Home", "Down", "Down", "Return"]
        );
        assert!(combo_shows(" b ", "B"));
        assert!(!combo_shows("Word", "Word Template"));
    }

    #[test]
    fn menu_item_target_only_matches_enabled_menu_items() {
        let el = |id: &str, role: &str, enabled: bool| UiElement {
            id: id.into(),
            role: role.into(),
            name: format!("{id}-name"),
            enabled,
            bus: ":1.9".into(),
            path: format!("/p/{id}"),
            ..Default::default()
        };
        let map = ElementMap::from_elements(vec![
            el("e1", "combo box", true),
            el("e2", "menu item", true),
            el("e3", "menu item", false),
            el("e4", "radio menu item", true),
        ]);
        let t = |id: &str| menu_item_target(&map, id);
        assert_eq!(
            t("e2").unwrap().unwrap(),
            ("e2-name".into(), ":1.9".into(), "/p/e2".into())
        );
        assert!(t("e4").unwrap().is_ok());
        assert!(t("e3").unwrap().is_err());
        // Not a menu item / unknown id: plain pointer click.
        assert!(t("e1").is_none());
        assert!(t("nope").is_none());
    }

    struct DummyBackend;

    #[async_trait]
    impl CompositorBackend for DummyBackend {
        fn name(&self) -> &'static str {
            "dummy"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(vec![WindowInfo {
                id: "0x1".into(),
                class: "test".into(),
                title: "Test Window".into(),
                workspace: "1".into(),
                rect: Rect::new(0, 0, 800, 600),
                focused: true,
                pid: Some(42),
            }])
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
    }

    #[tokio::test]
    async fn handles_initialize_tools_list_and_read_only_guard() {
        // A scratch state dir, so a real overlay running on the host doesn't flip `overlayCanvas`.
        let dir = std::env::temp_dir().join(format!("ldm-init-caps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut srv = McpServer::from_daemon(SharedDaemon::with_state_dir(
            Box::new(DummyBackend),
            true,
            dir.clone(),
        ));

        let init = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
            .await
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "linux-desktop-mcp");
        assert_eq!(init["result"]["desktopProtocol"], 1);
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["backend"],
            "dummy"
        );
        assert_eq!(init["result"]["capabilities"]["desktop"]["readOnly"], true);
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["cursorQuery"],
            false
        );
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["virtualScreen"],
            false
        );
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["overlayCanvas"],
            false
        );
        assert_eq!(init["result"]["capabilities"]["desktop"]["events"], true);
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["eventSettle"],
            init["result"]["capabilities"]["desktop"]["backgroundInput"]
        );
        assert_eq!(init["result"]["capabilities"]["desktop"]["launch"], false);

        assert!(
            srv.handle_request(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .await
                .is_none()
        );

        let list = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .await
            .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 27);

        let wins = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "desktop_list_windows", "arguments": {} }
            }))
            .await
            .unwrap();
        assert!(wins["result"]["isError"].is_null());

        let blocked = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "desktop_press", "arguments": { "x": 10, "y": 10 } }
            }))
            .await
            .unwrap();
        assert_eq!(blocked["result"]["isError"], true);
    }

    fn temp_state_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ldm-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn ocr_box_stays_inside_the_screen() {
        let screen = Rect::new(0, 0, 1920, 1080);
        // Middle: centred on the point.
        assert_eq!(ocr_box(960, 540, screen), Rect::new(800, 516, 320, 48));
        // YouTube's Save button near the bottom-right corner: shifted in, full size, point inside.
        let r = ocr_box(1842, 975, screen);
        assert_eq!(r, Rect::new(1600, 951, 320, 48));
        assert!(r.contains(1842, 975));
        assert_eq!(ocr_box(1915, 1078, screen), Rect::new(1600, 1032, 320, 48));
        // Top-left corner.
        assert_eq!(ocr_box(3, 2, screen), Rect::new(0, 0, 320, 48));
    }

    #[test]
    fn confirm_gate_matches_whole_words_only() {
        let labels = vec![
            "publish".to_string(),
            "save".to_string(),
            "post now".to_string(),
        ];
        assert_eq!(confirm_gate_match(&labels, "Save"), Some("save"));
        assert_eq!(confirm_gate_match(&labels, "  PUBLISH "), Some("publish"));
        assert_eq!(confirm_gate_match(&labels, "Post now"), Some("post now"));
        assert_eq!(confirm_gate_match(&labels, "Saved"), None);
        assert_eq!(confirm_gate_match(&labels, "Unsaved changes"), None);
        assert_eq!(confirm_gate_match(&labels, "Post"), None);
        assert_eq!(confirm_gate_match(&[], "Save"), None);
    }

    #[tokio::test]
    async fn confirm_before_refuses_gated_clicks_by_ocr_and_name() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        srv.daemon.set_fake_uinput(FakeUinput::default());
        srv.set_confirm_before("Publish|Save");
        // DummyBackend captures 16x16 for the 320x48 box around (500, 300): image px (6,4) 4x8
        // maps to screen (460, 288) 80x24, which covers the point.
        let tsv = |word: &str| {
            format!(
                "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                 5\t1\t1\t1\t1\t1\t6\t4\t4\t8\t95.0\t{word}\n"
            )
        };
        srv.daemon.set_fake_ocr_tsv(Some(tsv("Save")));
        let r = call_tool(
            &mut srv,
            "desktop_press",
            json!({"x": 500, "y": 300, "observe": "none"}),
        )
        .await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        let t = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            t.contains("needs the user's approval") && t.contains("desktop_request_screen"),
            "{t}"
        );
        // A name target is gated by its name, without OCR.
        let r = call_tool(
            &mut srv,
            "desktop_press",
            json!({"target": {"name": "Publish"}, "observe": "none"}),
        )
        .await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(r.to_string().contains("needs the user's approval"), "{r}");
        // Other text under the point: not gated (the click goes through to the fake device).
        srv.daemon.set_fake_ocr_tsv(Some(tsv("Next")));
        let r = call_tool(
            &mut srv,
            "desktop_press",
            json!({"x": 500, "y": 300, "observe": "none"}),
        )
        .await;
        assert!(!r.to_string().contains("needs the user's approval"), "{r}");
        // No gate configured: nothing is checked.
        srv.set_confirm_before("");
        srv.daemon.set_fake_ocr_tsv(Some(tsv("Save")));
        let r = call_tool(
            &mut srv,
            "desktop_press",
            json!({"x": 500, "y": 300, "observe": "none"}),
        )
        .await;
        assert!(!r.to_string().contains("needs the user's approval"), "{r}");
    }

    async fn call_tool(srv: &mut McpServer, name: &str, args: Value) -> Value {
        srv.handle_request(json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn panic_stop_blocks_mutating_tools_but_not_reads() {
        let dir = temp_state_dir("stop");
        let mut srv = McpServer::with_state_dir(Box::new(DummyBackend), false, dir.clone());
        activity::engage_stop(&dir).unwrap();

        for (tool, args) in [
            ("desktop_press", json!({ "x": 10, "y": 10 })),
            ("desktop_double_click", json!({ "x": 10, "y": 10 })),
            (
                "desktop_drag",
                json!({ "x1": 1, "y1": 1, "x2": 5, "y2": 5 }),
            ),
            ("desktop_scroll", json!({ "dy": -1 })),
            ("desktop_type", json!({ "text": "hi" })),
            ("desktop_hotkey", json!({ "keys": ["ctrl", "c"] })),
            ("desktop_focus", json!({ "window_id": "0x1" })),
        ] {
            let r = call_tool(&mut srv, tool, args).await;
            assert_eq!(r["result"]["isError"], true, "{tool}");
            assert!(
                r["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("panic stop is active"),
                "{tool}"
            );
        }
        // Every action inside a batch is gated too.
        let r = call_tool(
            &mut srv,
            "desktop_batch",
            json!({ "actions": [{ "tool": "desktop_press", "args": { "x": 1, "y": 1 } }] }),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("panic stop")
        );

        // Read-only tools keep working.
        let r = call_tool(&mut srv, "desktop_list_windows", json!({})).await;
        assert!(r["result"]["isError"].is_null());

        // Resume lifts the gate (the press then fails later for lack of /dev/uinput or succeeds,
        // but never with the panic-stop message).
        activity::release_stop(&dir).unwrap();
        let r = call_tool(&mut srv, "desktop_scroll", json!({ "x": 100, "dy": -3 })).await;
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(!text.contains("panic stop"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scroll_rejects_partial_x_without_y() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        let resp = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "desktop_scroll", "arguments": { "x": 100, "dy": -3 } }
            }))
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true);
    }

    #[test]
    fn encodes_rgb_jpeg_and_png() {
        let img = RgbImage::new(64, 48);
        let jpg = encode_rgb_jpeg(&img, 80).unwrap();
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]); // JPEG SOI magic
        let png = encode_rgb_png(&img).unwrap();
        assert_eq!(&png[..4], &[0x89, b'P', b'N', b'G']); // PNG magic
    }

    #[test]
    fn virtual_screen_refuses_what_belongs_on_the_users_screen() {
        let no = |n: &str, a: Value, confirm| virtual_screen_refusal(n, &a, confirm).is_some();
        assert!(no("desktop_request_screen", json!({}), false));
        // `--confirm-before` clicks still need the user, a handover never does.
        assert!(!no("desktop_request_screen", json!({"steps": []}), true));
        assert!(no(
            "desktop_request_screen",
            json!({"mode": "handover"}),
            true
        ));
        assert!(no("overlay_draw", json!({}), false));
        assert!(no("overlay_bubble", json!({"anchor": "e1"}), false));
        assert!(no(
            "overlay_bubble",
            json!({"anchor": {"x": 1, "y": 2}}),
            false
        ));
        assert!(!no("overlay_bubble", json!({"anchor": "corner"}), false));
        assert!(!no("overlay_bubble", json!({"text": "hi"}), false));
        assert!(!no("desktop_press", json!({}), false));
    }

    #[test]
    fn launch_takes_a_list_not_a_shell_line() {
        assert_eq!(
            parse_argv(&json!({"argv": ["gedit", "a b; rm x"]})).unwrap(),
            ["gedit", "a b; rm x"]
        );
        for bad in [
            json!({}),
            json!({"argv": "gedit a"}),
            json!({"argv": []}),
            json!({"argv": [" "]}),
            json!({"argv": ["a", 1]}),
            json!({"argv": ["a\0b"]}),
        ] {
            assert!(parse_argv(&bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn launch_is_neither_listed_nor_possible_on_the_users_desktop() {
        let mut srv =
            McpServer::with_state_dir(Box::new(DummyBackend), false, temp_state_dir("launch"));
        let list = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .await
            .unwrap();
        assert!(!list.to_string().contains("desktop_launch"));
        let r = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "desktop_launch", "arguments": {"argv": ["true"]}}}))
            .await
            .unwrap();
        assert!(r.to_string().contains("Launch blocked:"), "{r}");
    }

    #[test]
    fn resize_rgb_bilinear_preserves_solid_color_and_dimensions() {
        let mut src = RgbImage::new(100, 50);
        for px in src.pixels_mut() {
            *px = image::Rgb([120, 200, 40]);
        }
        let dst = resize_rgb_bilinear(&src, 64, 32);
        assert_eq!(dst.dimensions(), (64, 32));
        assert_eq!(dst.get_pixel(0, 0).0, [120, 200, 40]);
        assert_eq!(dst.get_pixel(63, 31).0, [120, 200, 40]);

        let h1 = sampled_frame_hash(&src);
        let h2 = sampled_frame_hash(&src);
        assert_eq!(h1, h2);
        src.put_pixel(10, 10, image::Rgb([1, 2, 3]));
        assert_ne!(h1, sampled_frame_hash(&src));
    }

    #[test]
    fn shot_transform_maps_offset_and_downscale() {
        // Logical 800x600 window at (100, 50), image downscaled to 400x300 (0.5 px per logical px).
        let t = shot_transform(Rect::new(100, 50, 800, 600), 400, 300);
        assert_eq!(t.to_screen(0, 0), (100, 50));
        assert_eq!(t.to_screen(200, 150), (500, 350));
        assert_eq!(t.to_screen(400, 300), (900, 650));
        assert_eq!(t.image_px_per_logical(), (0.5, 0.5));
    }

    #[test]
    fn hidpi_2x_region_maps_element_to_pixel_box() {
        // Logical 800x600 region captured at 2x (1600x1200) and downscaled to 1280 wide.
        let (out_w, out_h) = resized_dims(1600, 1200, 1280);
        assert_eq!((out_w, out_h), (1280, 960));
        let t = shot_transform(Rect::new(10, 20, 800, 600), out_w, out_h);
        let (sx, sy) = t.image_px_per_logical();
        assert!((sx - 1.6).abs() < 1e-9 && (sy - 1.6).abs() < 1e-9);
        // Element at logical (110, 120) size 50x25 -> region-relative (100, 100) -> px (160, 160) 80x40.
        let el = Rect::new(110, 120, 50, 25);
        let px = (
            ((el.x - t.origin_x) as f64 * sx).round() as i32,
            ((el.y - t.origin_y) as f64 * sy).round() as i32,
            (el.width as f64 * sx).round() as u32,
            (el.height as f64 * sy).round() as u32,
        );
        assert_eq!(px, (160, 160, 80, 40));
        // And the inverse maps the pixel box origin back to the logical element origin.
        assert_eq!(t.to_screen(160, 160), (110, 120));
        // Native width (no downscale) keeps full-resolution dims.
        assert_eq!(resized_dims(1600, 1200, 0), (1600, 1200));
        assert_eq!(resized_dims(1000, 500, 1280), (1000, 500));
    }

    #[tokio::test]
    async fn screenshot_coord_space_errors_without_screenshot_and_maps_after() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        let args = json!({ "x": 10, "y": 20, "coord_space": "screenshot" });
        let err = srv
            .session
            .resolve_target(&args, "element_id", "x", "y")
            .unwrap_err();
        assert!(format!("{err}").contains("desktop_snapshot"));

        srv.session.last_shot = Some(shot_transform(Rect::new(100, 50, 800, 600), 400, 300));
        assert_eq!(
            srv.session
                .resolve_target(&args, "element_id", "x", "y")
                .unwrap(),
            (120, 90)
        );
        // Default / explicit "screen" is passed through untouched.
        let plain = json!({ "x": 10, "y": 20 });
        assert_eq!(
            srv.session
                .resolve_target(&plain, "element_id", "x", "y")
                .unwrap(),
            (10, 20)
        );
        let bad = json!({ "x": 1, "y": 2, "coord_space": "nope" });
        assert!(
            srv.session
                .resolve_target(&bad, "element_id", "x", "y")
                .is_err()
        );

        // desktop_focus on the window the transform belongs to keeps it ...
        let focus = |id: u32, win: &str| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": "desktop_focus", "arguments": { "window_id": win } }
            })
        };
        srv.session.window_key = Some("0x1".into());
        srv.handle_request(focus(9, "0x1")).await.unwrap();
        assert!(srv.session.last_shot.is_some());
        assert_eq!(srv.session.window_key.as_deref(), Some("0x1"));
        // ... but focusing a different window invalidates it.
        srv.session.window_key = Some("0x2".into());
        srv.handle_request(focus(10, "0x1")).await.unwrap();
        assert!(srv.session.last_shot.is_none());
    }

    #[test]
    fn socket_dir_and_stale_socket_safety() {
        let base = std::env::temp_dir().join(format!("ldm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Created with 0700 and accepted in strict mode.
        let dir = base.join("priv");
        prepare_socket_dir(&dir, true).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        prepare_socket_dir(&dir, true).unwrap();

        // Existing dir with loose permissions is refused in strict mode.
        let loose = base.join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_socket_dir(&loose, true).is_err());
        assert!(prepare_socket_dir(&loose, false).is_ok());

        // Regular files are never removed; LIVE sockets are refused; stale sockets are removed.
        let file = base.join("regular");
        std::fs::write(&file, b"x").unwrap();
        assert!(remove_stale_socket(&file).is_err());
        assert!(file.exists());
        let sock = base.join("s.sock");
        {
            let _l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            assert!(
                remove_stale_socket(&sock).is_err(),
                "must refuse to unlink a live listening socket"
            );
            assert!(sock.exists());
        }
        // Once the listener is dropped, the socket is stale and cleanly removed.
        remove_stale_socket(&sock).unwrap();
        assert!(!sock.exists());
        remove_stale_socket(&sock).unwrap(); // missing path is fine

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fallback_socket_path_is_per_user() {
        let dir = fallback_socket_dir();
        assert!(dir.to_string_lossy().starts_with("/tmp/linux-desktop-mcp-"));
        assert_ne!(current_uid(), u32::MAX);
    }

    #[test]
    fn detects_terminal_classes_and_paste_keys() {
        assert!(is_terminal_class("kitty"));
        assert!(is_terminal_class("Alacritty"));
        assert!(is_terminal_class("com.mitchellh.ghostty"));
        assert!(!is_terminal_class("firefox"));
        assert!(!is_terminal_class("stellarium")); // exact match, not prefix ("st")
        assert_eq!(
            paste_keys_for(Some("kitty"), None),
            vec!["ctrl", "shift", "v"]
        );
        assert_eq!(paste_keys_for(Some("firefox"), None), vec!["ctrl", "v"]);
        assert_eq!(paste_keys_for(None, None), vec!["ctrl", "v"]);
        assert_eq!(
            paste_keys_for(Some("kitty"), Some(vec!["shift".into(), "insert".into()])),
            vec!["shift", "insert"]
        );
    }

    async fn call(srv: &mut McpServer, name: &str, args: Value) -> Value {
        srv.handle_request(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .await
        .unwrap()["result"]
            .clone()
    }

    fn text_of(r: &Value) -> String {
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn win(id: &str, class: &str, ws: &str, focused: bool) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            class: class.into(),
            title: format!("{class} title"),
            workspace: ws.into(),
            rect: Rect::new(0, 0, 100, 100),
            focused,
            pid: Some(7),
        }
    }

    #[test]
    fn focus_taken_by_a_background_app_goes_back_to_the_user() {
        let user = win("0xa", "kitty", "1", true);
        let mut app = win("0xb", "python3", "9", false);
        app.pid = Some(42);
        let mut popup = win("0xc", "python3", "9", true);
        popup.pid = Some(42);
        let before = vec![user.clone(), app.clone()];
        let mut user_after = user.clone();
        user_after.focused = false;
        let after = vec![user_after.clone(), app.clone(), popup];
        assert_eq!(focus_to_restore("0xb", &before, &after).unwrap().id, "0xa");
        // Focus unchanged, or moved by the user to an unrelated window: left alone.
        assert!(focus_to_restore("0xb", &before, &before).is_none());
        let mut other = win("0xd", "firefox", "3", true);
        other.pid = Some(9);
        assert!(focus_to_restore("0xb", &before, &[user_after, app, other]).is_none());
    }

    #[test]
    fn windows_are_found_by_an_earlier_title() {
        let mut app = win("0xb", "gtk3_app.py", "9", false);
        app.title = "Account".into();
        let other = win("0xa", "kitty", "1", true);
        let mut past = HashMap::new();
        remember_titles(&mut past, &[other.clone(), app.clone()]);
        app.title = "LOADED".into();
        let now = vec![other, app];
        remember_titles(&mut past, &now);
        let (args, note) = resolve_past_titles(&past, &now, &json!({"window": "Account"})).unwrap();
        assert_eq!(args["window"], "0xb");
        assert!(note.contains("now titled \"LOADED\""), "{note}");
        let batch =
            json!({"actions": [{"tool": "desktop_snapshot", "args": {"window_id": "account"}}]});
        let (args, _) = resolve_past_titles(&past, &now, &batch).unwrap();
        assert_eq!(args["actions"][0]["args"]["window_id"], "0xb");
        let (args, _) = resolve_past_titles(
            &past,
            &now,
            &json!({"window": {"title": "Account"}, "target": {"name": "x", "window": "Account"}}),
        )
        .unwrap();
        assert_eq!(args["window"]["title"], "LOADED");
        assert_eq!(args["target"]["window"], "0xb");
        // A title that still matches, or never existed, is left alone.
        assert!(resolve_past_titles(&past, &now, &json!({"window": "LOADED"})).is_none());
        assert!(resolve_past_titles(&past, &now, &json!({"window": "Signup"})).is_none());
    }

    #[test]
    fn workspace_guard_decisions() {
        let allowed = vec!["9".to_string()];
        let ws = vec![
            win("0xa", "kitty", "1", true),
            win("0xb", "calc", "9", false),
        ];
        assert_eq!(
            input_block_reason(&allowed, &ws).unwrap(),
            "Input blocked: focused window kitty is on workspace 1 (allowed: 9)"
        );
        let ws9 = vec![
            win("0xa", "kitty", "1", false),
            win("0xb", "calc", "9", true),
        ];
        assert!(input_block_reason(&allowed, &ws9).is_none());
        assert!(input_block_reason(&[], &ws).is_none());
        assert!(
            input_block_reason(&allowed, &[win("0xa", "k", "9", false)])
                .unwrap()
                .contains("no focused window")
        );
        // Focus: by address, by class selector, unknown selector.
        assert!(focus_block_reason(&allowed, &ws, "0xb").is_none());
        assert!(focus_block_reason(&allowed, &ws, "class:calc").is_none());
        assert!(focus_block_reason(&allowed, &ws, "Calc").is_none());
        assert!(
            focus_block_reason(&allowed, &ws, "0xa")
                .unwrap()
                .contains("workspace 1 (allowed: 9)")
        );
        assert!(
            focus_block_reason(&allowed, &ws, "nope")
                .unwrap()
                .contains("no window matches")
        );
    }

    struct WsBackend(Vec<WindowInfo>);

    #[async_trait::async_trait]
    impl CompositorBackend for WsBackend {
        fn name(&self) -> &'static str {
            "ws"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(self.0.clone())
        }
        async fn focus_window(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(1, 1))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
    }

    #[tokio::test]
    async fn allow_workspace_blocks_input_focus_and_batch_but_not_reads() {
        let windows = vec![
            win("0xa", "kitty", "1", true),
            win("0xb", "calc", "9", false),
        ];
        let mut srv = McpServer::with_backend(Box::new(WsBackend(windows)), false);
        srv.set_allowed_workspaces(vec!["9".into()]);

        // Focused window is on ws 1: every input tool is refused.
        let r = call(
            &mut srv,
            "desktop_press",
            json!({ "x": 1, "y": 1, "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(
            text_of(&r)
                .contains("Input blocked: focused window kitty is on workspace 1 (allowed: 9)"),
            "{}",
            text_of(&r)
        );
        // Focusing a ws-9 window is allowed (the way back); a ws-1 window is refused.
        let r = call(
            &mut srv,
            "desktop_focus",
            json!({ "window_id": "0xb", "observe": "none" }),
        )
        .await;
        assert_eq!(text_of(&r), "Focused window 0xb");
        let r = call(
            &mut srv,
            "desktop_focus",
            json!({ "window_id": "0xa", "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(text_of(&r).contains("Focus blocked"), "{}", text_of(&r));
        // Batch checks before each action: the wait passes, the press is blocked.
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({
                "observe": "none",
                "step_delay_ms": 0,
                "actions": [
                    { "tool": "desktop_wait", "args": { "ms": 1 } },
                    { "tool": "desktop_press", "args": { "x": 1, "y": 1 } }
                ]
            }),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(t.contains("action 2") && t.contains("Input blocked"), "{t}");
        // Read-only tools are unaffected.
        let r = call(&mut srv, "desktop_list_windows", json!({})).await;
        assert!(r.get("isError").is_none());

        // Focused window on an allowed workspace: the guard passes (stale id error instead).
        let windows = vec![win("0xb", "calc", "9", true)];
        let mut srv = McpServer::with_backend(Box::new(WsBackend(windows)), false);
        srv.set_allowed_workspaces(vec!["9".into()]);
        let r = call(
            &mut srv,
            "desktop_press",
            json!({ "element_id": "e1", "observe": "none" }),
        )
        .await;
        assert!(text_of(&r).contains("stale"), "{}", text_of(&r));
    }

    #[test]
    fn target_label_resolves_window_ids_to_class() {
        let ws = vec![
            win("0x55563f", "firefox", "9", false),
            win("0x2", "kitty", "1", true),
        ];
        assert_eq!(target_label(&ws, Some("0x55563f")), "firefox");
        assert_eq!(target_label(&ws, Some("class:kitty")), "kitty");
        assert_eq!(target_label(&ws, Some("fire")), "firefox");
        assert_eq!(target_label(&ws, None), "kitty");
        assert_eq!(target_label(&ws, Some("0xdead")), "0xdead");
    }

    #[test]
    fn diff_baseline_resets_on_scope_change_and_ignores_coords_toggle() {
        let opts_with_coords = ViewOpts {
            coords: true,
            ..Default::default()
        };
        let prev = PrevView {
            window_key: "w".into(),
            view_opts: normalized_view_opts(&opts_with_coords),
            scope_key: "scoped to modal dialog \"Save\"".into(),
            lines: vec![("e1".into(), "btn OK".into())],
        };
        // Same scope with coords=false (as in observe("diff")): still diffs against previous!
        let (b, changed) = diff_baseline(
            Some(&prev),
            "w",
            &ViewOpts::default(),
            "scoped to modal dialog \"Save\"",
        );
        assert!(b.is_some() && !changed);
        // Modal closed: no baseline, flagged as a scope change.
        let (b, changed) = diff_baseline(Some(&prev), "w", &ViewOpts::default(), "");
        assert!(b.is_none() && changed);
        // Different window or view: plain full snapshot, no note.
        let (b, changed) = diff_baseline(Some(&prev), "other", &ViewOpts::default(), "");
        assert!(b.is_none() && !changed);
        assert!(
            diff_baseline(None, "w", &ViewOpts::default(), "")
                .0
                .is_none()
        );
    }

    #[tokio::test]
    async fn json_rpc_validation_and_workspace_comma_and_point_guard() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), true);
        // Non-object JSON -> -32600.
        let bad = srv.handle_request(json!(123)).await.unwrap();
        assert_eq!(bad["error"]["code"], -32600);
        // Missing tools/call name -> -32602.
        let bad_params = srv
            .handle_request(json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {}
            }))
            .await
            .unwrap();
        assert_eq!(bad_params["error"]["code"], -32602);

        // Comma splitting in set_allowed_workspaces.
        srv.set_allowed_workspaces(vec!["9, 10".into()]);
        assert_eq!(srv.daemon.allowed_workspaces(), vec!["9", "10"]);

        // Multi-monitor point guard rejects clicks on disallowed workspace windows.
        let mut w1 = win("0xa", "kitty", "1", false);
        w1.rect = Rect::new(1920, 0, 1920, 1080);
        let mut w9 = win("0xb", "calc", "9", true);
        w9.rect = Rect::new(0, 0, 1920, 1080);
        let ws = vec![w1, w9];
        assert!(point_block_reason(&["9".into()], &ws, None, 500, 500).is_none());
        assert!(point_block_reason(&["9".into()], &ws, None, 2100, 500).is_some());
        // A window on a hidden workspace under the point (e.g. in a gap between tiles) can't be
        // clicked, so it doesn't block; one on a visible disallowed workspace still does.
        let gap = [win("0x1", "kitty", "2", false)];
        assert!(point_block_reason(&["9".into()], &gap, Some(&["9".into()]), 50, 50).is_none());
        assert!(
            point_block_reason(&["9".into()], &gap, Some(&["9".into(), "2".into()]), 50, 50)
                .is_some()
        );

        // Bounds check on ShotTransform::to_screen_checked.
        let t = shot_transform(Rect::new(0, 0, 1920, 1080), 960, 540);
        assert!(t.to_screen_checked(100, 100).is_ok());
        assert!(t.to_screen_checked(2000, 100).is_err());
    }

    #[test]
    fn step_delay_ms_defaults_and_clamps() {
        assert_eq!(step_delay_ms(&json!({})), 60);
        assert_eq!(step_delay_ms(&json!({ "step_delay_ms": 0 })), 0);
        assert_eq!(step_delay_ms(&json!({ "step_delay_ms": 250 })), 250);
        assert_eq!(step_delay_ms(&json!({ "step_delay_ms": 99999 })), 2000);
        assert_eq!(step_delay_ms(&json!({ "step_delay_ms": -5 })), 60);
    }

    #[test]
    fn settle_ms_defaults_and_clamps() {
        assert_eq!(settle_ms(&json!({})), 150);
        assert_eq!(settle_ms(&json!({ "settle_ms": 0 })), 0);
        assert_eq!(settle_ms(&json!({ "settle_ms": 99999 })), 5000);
        assert_eq!(auto_settle_cap_ms(&json!({})), 1000);
        assert_eq!(auto_settle_cap_ms(&json!({ "settle_ms": 250 })), 250);
        assert_eq!(auto_settle_cap_ms(&json!({ "settle_ms": 99999 })), 5000);
        assert_eq!(parse_settle_mode(&json!({})).unwrap(), SettleMode::Fixed);
        assert_eq!(
            parse_settle_mode(&json!({ "settle": "fixed" })).unwrap(),
            SettleMode::Fixed
        );
        assert_eq!(
            parse_settle_mode(&json!({ "settle": "auto" })).unwrap(),
            SettleMode::Auto
        );
        assert!(parse_settle_mode(&json!({ "settle": "bogus" })).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn settle_auto_reports_settled_ms_and_tracks_synthetic_events() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        srv.daemon.set_a11y_available_override(Some(true));
        srv.daemon.set_fake_uinput(FakeUinput::default());
        srv.daemon.set_fake_walks(vec![ElementMap::default()]);

        // Capability advertises eventSettle: true when AT-SPI is available (and false in vision-only).
        let init = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
            .await
            .unwrap();
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["eventSettle"],
            true
        );

        // Synthetic event arrives at t=15 ms -> quiet for 50 ms -> settles at 65 ms (< 150 ms fixed).
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        srv.daemon.set_fake_settle_rx(rx);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ = tx.send(()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let resp = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "desktop_press",
                    "arguments": { "x": 100, "y": 100, "observe": "diff", "settle": "auto" }
                }
            }))
            .await
            .unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("settled_ms=65"),
            "expected settled_ms=65 in reply, got:\n{text}"
        );

        // First event arriving late at 120 ms (< 150 ms initial wait) -> 120 + 50 = 170 ms.
        let (tx_late, rx_late) = tokio::sync::mpsc::channel(8);
        srv.daemon.set_fake_settle_rx(rx_late);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = tx_late.send(()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let resp_late = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "desktop_press",
                    "arguments": { "x": 100, "y": 100, "observe": "diff", "settle": "auto" }
                }
            }))
            .await
            .unwrap();
        let text_late = resp_late["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text_late.contains("settled_ms=170"),
            "expected settled_ms=170 for first event at 120 ms, got:\n{text_late}"
        );

        // Zero events: waits fixed default 150 ms (never observes earlier than fixed).
        let (_tx_silent, rx_silent) = tokio::sync::mpsc::channel(8);
        srv.daemon.set_fake_settle_rx(rx_silent);
        let resp_silent = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": {
                    "name": "desktop_press",
                    "arguments": { "x": 100, "y": 100, "observe": "diff", "settle": "auto" }
                }
            }))
            .await
            .unwrap();
        let text_silent = resp_silent["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            text_silent.contains("settled_ms=150"),
            "expected settled_ms=150 when no event arrives, got:\n{text_silent}"
        );

        // Fallback when eventSettle is false: behaves as fixed (150 ms) and still reports settled_ms.
        srv.daemon.set_a11y_available_override(Some(false));
        let init_off = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 3, "method": "initialize"}))
            .await
            .unwrap();
        assert_eq!(
            init_off["result"]["capabilities"]["desktop"]["eventSettle"],
            false
        );

        let resp_fb = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "desktop_press",
                    "arguments": { "x": 100, "y": 100, "observe": "diff", "settle": "auto", "settle_ms": 120 }
                }
            }))
            .await
            .unwrap();
        let text_fb = resp_fb["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text_fb.contains("settled_ms=120"),
            "expected fixed fallback settled_ms=120, got:\n{text_fb}"
        );

        // Invalid settle mode returns an error before sending input.
        let bad = srv
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "desktop_press",
                    "arguments": { "x": 100, "y": 100, "settle": "invalid" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert!(
            bad["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Invalid `settle` mode")
        );
    }

    #[tokio::test]
    async fn observe_none_returns_bare_action_result() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        let r = call(
            &mut srv,
            "desktop_focus",
            json!({ "window_id": "0x1", "observe": "none" }),
        )
        .await;
        assert_eq!(text_of(&r), "Focused window 0x1");
        // Default observe still returns the action result first; the observation (or an
        // `observe failed:` note when no AT-SPI2 bus is reachable) is appended after it.
        let r = call(
            &mut srv,
            "desktop_focus",
            json!({ "window_id": "0x1", "settle_ms": 0 }),
        )
        .await;
        assert!(r["isError"].is_null());
        assert!(text_of(&r).starts_with("Focused window 0x1\n"));
    }

    #[tokio::test]
    async fn batch_validates_and_reports_failing_index() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        let ok = call(
            &mut srv,
            "desktop_batch",
            json!({
                "observe": "none",
                "actions": [{ "tool": "desktop_wait", "args": { "ms": 1 } }]
            }),
        )
        .await;
        assert!(ok["isError"].is_null());
        assert_eq!(text_of(&ok).trim(), "1. desktop_wait: Waited 1ms");

        let nested = call(
            &mut srv,
            "desktop_batch",
            json!({
                "observe": "none",
                "actions": [
                    { "tool": "desktop_wait", "args": { "ms": 1 } },
                    { "tool": "desktop_batch", "args": {} },
                    { "tool": "desktop_wait", "args": { "ms": 1 } }
                ]
            }),
        )
        .await;
        assert_eq!(nested["isError"], true);
        let t = text_of(&nested);
        assert!(
            t.contains("action 2") && t.contains("nested") && t.contains("1. desktop_wait"),
            "{t}"
        );
        assert!(!t.contains("3. desktop_wait"));

        let many: Vec<Value> = (0..101)
            .map(|_| json!({ "tool": "desktop_wait", "args": {} }))
            .collect();
        let r = call(&mut srv, "desktop_batch", json!({ "actions": many })).await;
        assert_eq!(r["isError"], true);
        let r = call(&mut srv, "desktop_batch", json!({ "actions": [] })).await;
        assert_eq!(r["isError"], true);
    }

    #[tokio::test]
    async fn batch_respects_read_only_per_action() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), true);
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({
                "observe": "none",
                "actions": [
                    { "tool": "desktop_wait", "args": { "ms": 1 } },
                    { "tool": "desktop_press", "args": { "x": 1, "y": 1 } }
                ]
            }),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(t.contains("action 2") && t.contains("--read-only"), "{t}");
    }

    #[tokio::test]
    async fn get_text_rejects_missing_and_stale_ids() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), true);
        assert_eq!(
            call(&mut srv, "desktop_get_text", json!({})).await["isError"],
            true
        );
        let r = call(&mut srv, "desktop_get_text", json!({ "element_id": "e7" })).await;
        assert_eq!(r["isError"], true);
        assert!(text_of(&r).contains("stale"));
    }

    #[tokio::test]
    async fn get_text_never_reads_password_fields() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), true);
        let mut pwd = mk("password text", "Password", "/p");
        pwd.id = "e1".into();
        srv.session.elements = ElementMap::from_elements(vec![pwd]);
        // Returns before any AT-SPI2 read, so this works without a live bus.
        let r = call(&mut srv, "desktop_get_text", json!({ "element_id": "e1" })).await;
        assert_ne!(r["isError"], true);
        let t = text_of(&r);
        assert!(
            t.contains("contents are not read") && t.contains("Password"),
            "{t}"
        );
        assert!(is_secret_role("password text") && !is_secret_role("entry"));
    }

    fn mk(role: &str, name: &str, path: &str) -> crate::a11y::element_map::UiElement {
        crate::a11y::element_map::UiElement {
            bus: ":1.1".into(),
            path: path.into(),
            role: role.into(),
            name: name.into(),
            rect: Rect::new(10, 10, 80, 24),
            enabled: true,
            ..Default::default()
        }
    }

    fn dialog_map() -> ElementMap {
        ElementMap::from_elements(vec![
            mk("push button", "Save", "/a"),
            mk("push button", "Save As", "/b"),
            mk("entry", "Name", "/c"),
            mk("combo box", "Filter", "/d"),
            mk("push button", "Save", "/e"),
        ])
    }

    fn fake_server(maps: Vec<ElementMap>) -> McpServer {
        let srv =
            McpServer::with_state_dir(Box::new(DummyBackend), false, temp_state_dir("targets"));
        srv.daemon.set_fake_walks(maps);
        srv
    }

    fn block_text(v: &[Value]) -> String {
        v[0]["text"].as_str().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn name_filter_reads_past_the_cut_and_outside_the_visible_area() {
        let mut long = mk(
            "status bar",
            "Account created for Priya Raman. Confir…",
            "/msg",
        );
        long.full_name = Some("Account created for Priya Raman. Confirmation code: K7Q-410".into());
        let mut far = mk("label", "Zip code", "/far");
        far.offscreen = true;
        let map = || ElementMap::from_elements(vec![long.clone(), far.clone()]);
        let mut srv = fake_server(vec![map(), map()]);
        let out = block_text(
            &srv.session
                .tool_snapshot(
                    &json!({"window_id": "all", "filter": {"name": "code"}}),
                    None,
                )
                .await
                .unwrap(),
        );
        assert!(out.contains("Confirmation code: K7Q-410"), "{out}");
        assert!(out.contains("\"Zip code\" (scrolled out)"), "{out}");
        // Nothing found is about the filter, not a reason to switch to screenshots.
        let out = block_text(
            &srv.session
                .tool_snapshot(
                    &json!({"window_id": "all", "filter": {"name": "xyz"}}),
                    None,
                )
                .await
                .unwrap(),
        );
        assert!(
            out.contains("nothing in this window matches the filter; 2 elements"),
            "{out}"
        );
        assert!(!out.contains("vision fallback"), "{out}");
    }

    #[tokio::test]
    async fn interactive_only_views_name_new_text() {
        let btn = mk("push button", "Create account", "/b");
        let head = mk("heading", "Sign up", "/h");
        let msg = mk("status bar", "Code: K7Q-410", "/m");
        let before = ElementMap::from_elements(vec![head.clone(), btn.clone()]);
        let after = ElementMap::from_elements(vec![head, btn, msg]);
        let mut srv = fake_server(vec![before, after]);
        let args = json!({"window_id": "0x1", "interactive_only": true});
        let out = block_text(&srv.session.tool_snapshot(&args, None).await.unwrap());
        assert!(
            out.contains("1 text elements left out by interactive_only"),
            "{out}"
        );
        let out = srv.session.observe("diff", 0, false).await.unwrap();
        assert!(out.contains("(new text: \"Code: K7Q-410\")"), "{out}");
        assert!(!out.contains("Sign up"), "{out}");
    }

    #[tokio::test]
    async fn changes_outside_the_visible_area_are_reported_after_a_press_there() {
        let off = |role: &str, name: &str, path: &str| {
            let mut e = mk(role, name, path);
            e.offscreen = true;
            e
        };
        let top = mk("label", "Your orders", "/top");
        let row = off("label", "Order #4821", "/r");
        let status = off("label", "Shipped via UPS", "/s");
        let mut srv = fake_server(vec![
            ElementMap::from_elements(vec![top.clone()]),
            ElementMap::from_elements(vec![top.clone(), row.clone(), status]),
        ]);
        srv.session.offscreen_before = Some((
            "w".into(),
            [&top, &row]
                .map(|e| ((e.bus.clone(), e.path.clone()), e.name.clone()))
                .into(),
        ));
        let out = srv.session.observe("diff", 0, false).await.unwrap();
        assert!(
            out.contains("(changed outside the visible area: \"Shipped via UPS\")"),
            "{out}"
        );
        assert!(srv.session.offscreen_before.is_none());
    }

    #[tokio::test]
    async fn qt_dropdowns_are_not_opened_on_a_hidden_workspace() {
        struct Shown(&'static str);
        #[async_trait]
        impl CompositorBackend for Shown {
            fn name(&self) -> &'static str {
                "shown"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                Ok(vec![
                    win("0x1", "qt-app", "9", false),
                    win("0x2", "user", "1", true),
                ])
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                Ok(())
            }
            async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
                Ok(RgbImage::new(16, 16))
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, 1920, 1080))
            }
            async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
                Ok(Some(vec![self.0.to_string()]))
            }
        }
        // (visible workspace, the dropdown's actions, opened)
        for (visible, actions, opened) in [
            ("1", vec!["ShowMenu", "Press"], false),
            ("9", vec!["ShowMenu", "Press"], true),
            ("1", vec!["press"], true), // GTK3 keeps to itself
        ] {
            let dir = temp_state_dir("qt-dropdown");
            let daemon = SharedDaemon::with_state_dir(Box::new(Shown(visible)), false, dir.clone());
            let mut fake = FakeAtspi::default();
            fake.nodes.insert(
                "/c".into(),
                FakeAtspiNode {
                    actions: actions.iter().map(|a| a.to_string()).collect(),
                    action_succeeds: true,
                    ..Default::default()
                },
            );
            daemon.set_fake_atspi(fake);
            let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
            let mut combo = mk("combo box", "Choose…", "/c");
            combo.id = "e1".into();
            combo.bus = ":1.5".into();
            sess.elements = ElementMap::from_elements(vec![combo]);
            sess.window_key = Some("0x1".into());
            let res = sess
                .tool_press(
                    &json!({"element_id": "e1"}),
                    None,
                    &mut InputAccess::lent(&daemon, &mut InputState::default()),
                )
                .await;
            assert_eq!(res.is_ok(), opened, "{visible} {actions:?}: {res:?}");
            assert_eq!(!daemon.fake_atspi_log().is_empty(), opened);
            if let Err(e) = res {
                assert!(format!("{e:#}").contains("desktop_type"), "{e:#}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_dropdown_option_that_did_not_commit_is_not_a_success() {
        // Qt5: the item's action "succeeds", the dropdown keeps its choice.
        for (after, ok) in [("Choose…", false), ("Pro", true)] {
            let mut els = vec![
                mk("combo box", "Choose…", "/c"),
                mk("list item", "Choose…", "/c/0"),
                mk("list item", "Pro", "/c/1"),
            ];
            for (i, e) in els.iter_mut().enumerate() {
                e.id = format!("e{}", i + 1);
                e.bus = ":1.5".into();
                e.parent = (i > 0).then_some(0);
            }
            let mut srv = fake_server(vec![]);
            srv.session.elements = ElementMap::from_elements(els);
            srv.session.window_key = Some("0x1".into());
            let mut fake = FakeAtspi::default();
            fake.nodes.insert(
                "/c".into(),
                FakeAtspiNode {
                    name: Some(after.into()),
                    ..Default::default()
                },
            );
            fake.nodes.insert(
                "/c/1".into(),
                FakeAtspiNode {
                    actions: vec!["Toggle".into()],
                    action_succeeds: true,
                    ..Default::default()
                },
            );
            srv.daemon.set_fake_atspi(fake);
            let daemon = Arc::clone(&srv.daemon);
            let mut input = InputState::default();
            let res = srv
                .session
                .tool_press(
                    &json!({"element_id": "e3"}),
                    None,
                    &mut InputAccess::lent(&daemon, &mut input),
                )
                .await;
            match res {
                Ok(v) => assert!(ok, "{}", block_text(&v)),
                Err(e) => {
                    let e = format!("{e:#}");
                    assert!(!ok && e.contains("still shows `Choose…`"), "{e}");
                }
            }
        }
    }

    #[test]
    fn a_row_that_cannot_be_pressed_names_its_button() {
        let mut row = mk("table row", "Order #4821", "/row");
        let mut btn = mk("push button", "Details", "/row/b");
        btn.parent = Some(0);
        row.id = "e1".into();
        btn.id = "e2".into();
        let mut srv = fake_server(vec![]);
        srv.session.elements = ElementMap::from_elements(vec![row, btn]);
        let id = srv.session.elements.elements()[0].id.clone();
        let hint = srv.session.pressable_inside(&id, "Order #4821");
        assert!(
            hint.contains("It contains btn \"Details\"")
                && hint.contains("\"near\":\"Order #4821\""),
            "{hint}"
        );
    }

    #[tokio::test]
    async fn name_target_prefers_the_on_screen_enabled_match() {
        // YouTube's upload dialog keeps a hidden "Next" before the live one.
        let mut hidden = mk("push button", "Next", "/hidden");
        hidden.offscreen = true;
        let live = mk("push button", "Next", "/live");
        let mut disabled = mk("push button", "Next", "/off");
        disabled.enabled = false;
        let mut srv = fake_server(vec![ElementMap::from_elements(vec![
            hidden, disabled, live,
        ])]);
        let (id, note) = srv
            .session
            .resolve_name_target(&json!({"name": "Next", "role": "btn"}))
            .await
            .unwrap();
        assert_eq!(srv.session.elements.get(&id).unwrap().path, "/live");
        assert!(note.contains("only one on screen and enabled"), "{note}");
    }

    #[tokio::test]
    async fn name_target_resolves_role_nth_exact_and_keeps_ids_stable() {
        let mut srv = fake_server(vec![dialog_map()]);
        let (id, note) = srv
            .session
            .resolve_name_target(&json!({"name": "save", "role": "btn"}))
            .await
            .unwrap();
        assert_eq!(srv.session.elements.get(&id).unwrap().path, "/a");
        assert!(note.contains("matched 3; used first"), "{note}");
        let (id2, note2) = srv
            .session
            .resolve_name_target(&json!({"name": "save", "role": "btn", "nth": 2}))
            .await
            .unwrap();
        assert_eq!(srv.session.elements.get(&id2).unwrap().path, "/e");
        assert!(!note2.contains("used first"));
        let (id3, _) = srv
            .session
            .resolve_name_target(&json!({"name": "Save", "role": "btn", "exact": true, "nth": 0}))
            .await
            .unwrap();
        // Same bus+path -> same id across fresh walks.
        assert_eq!(id3, id);
        let (cmb, note) = srv
            .session
            .resolve_name_target(&json!({"role": "cmb"}))
            .await
            .unwrap();
        assert_eq!(srv.session.elements.get(&cmb).unwrap().name, "Filter");
        assert!(note.is_empty());
        // `nth` out of range and bad specs are errors.
        let e = srv
            .session
            .resolve_name_target(&json!({"name": "Save", "role": "btn", "nth": 9, "timeout_ms": 0}))
            .await
            .unwrap_err();
        assert!(format!("{e}").contains("out of range"), "{e}");
        assert!(srv.session.resolve_name_target(&json!({})).await.is_err());
        assert!(
            srv.session
                .resolve_name_target(&json!("Save"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn name_target_no_match_lists_candidates_after_timeout() {
        let mut srv = fake_server(vec![dialog_map()]);
        let t0 = std::time::Instant::now();
        let e = srv
            .session
            .resolve_name_target(&json!({"name": "Savee", "role": "btn", "timeout_ms": 250}))
            .await
            .unwrap_err();
        let msg = format!("{e}");
        assert!(t0.elapsed() >= Duration::from_millis(250));
        assert!(msg.contains("No element matched"), "{msg}");
        assert!(
            msg.contains("candidates:") && msg.contains("btn \"Save As\""),
            "{msg}"
        );
        // No role/name overlap at all: points at snapshot.
        let e = srv
            .session
            .resolve_name_target(&json!({"name": "zzz", "timeout_ms": 0}))
            .await
            .unwrap_err();
        assert!(format!("{e}").contains("no similar elements"), "{e}");
    }

    #[tokio::test]
    async fn name_target_retries_until_element_appears() {
        let empty = ElementMap::from_elements(vec![mk("label", "Loading", "/z")]);
        let mut srv = fake_server(vec![empty.clone(), empty, dialog_map()]);
        let (id, _) = srv
            .session
            .resolve_name_target(&json!({"name": "Save As", "role": "btn", "timeout_ms": 2000}))
            .await
            .unwrap();
        assert_eq!(srv.session.elements.get(&id).unwrap().path, "/b");
    }

    #[tokio::test]
    async fn args_targets_fill_element_ids_and_reject_ambiguity() {
        let mut srv = fake_server(vec![dialog_map()]);
        let (a, notes) = srv
            .session
            .resolve_args_targets(
                "desktop_drag",
                &json!({"from_target": {"name": "Name"}, "to_target": {"name": "Filter"}, "steps": 3}),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a["steps"], 3);
        assert!(a.get("from_target").is_none());
        assert_eq!(
            srv.session
                .elements
                .get(a["from_id"].as_str().unwrap())
                .unwrap()
                .path,
            "/c"
        );
        assert_eq!(
            srv.session
                .elements
                .get(a["to_id"].as_str().unwrap())
                .unwrap()
                .path,
            "/d"
        );
        assert!(notes.is_empty());
        // Element-id path is untouched.
        assert!(
            srv.session
                .resolve_args_targets("desktop_press", &json!({"element_id": "e1"}))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            srv.session
                .resolve_args_targets(
                    "desktop_press",
                    &json!({"element_id": "e1", "target": {"name": "Save"}})
                )
                .await
                .is_err()
        );
        let mut c = vec![json!({"type": "text", "text": "Clicked Left at (1, 2)\nmore"})];
        ClientSession::apply_target_notes(&mut c, &["matched 3; used first".into()]);
        assert_eq!(
            c[0]["text"],
            "Clicked Left at (1, 2) [matched 3; used first]\nmore"
        );
    }

    #[tokio::test]
    async fn wait_for_immediate_after_polls_timeout_and_windows() {
        // Immediate success.
        let mut srv = fake_server(vec![dialog_map()]);
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"target": {"name": "Filter", "role": "cmb"}, "observe": "none"}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert!(
            text_of(&r).contains("Condition met after"),
            "{}",
            text_of(&r)
        );
        assert!(text_of(&r).contains("1 poll(s)"));

        // Success after N polls: two walks without the element, then it appears.
        let empty = ElementMap::from_elements(vec![mk("label", "x", "/z")]);
        let mut srv = fake_server(vec![empty.clone(), empty, dialog_map()]);
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"target": {"name": "Save As"}, "timeout_ms": 3000, "observe": "none"}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert!(text_of(&r).contains("3 poll(s)"), "{}", text_of(&r));

        // disappears: present, present, gone.
        let mut srv = fake_server(vec![dialog_map(), dialog_map(), ElementMap::default()]);
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"target": {"name": "Save As"}, "state": "disappears", "observe": "none"}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert!(text_of(&r).contains("3 poll(s)"));

        // Timeout reports the last state seen.
        let mut srv = fake_server(vec![dialog_map()]);
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"target": {"name": "Nope"}, "timeout_ms": 200, "observe": "none"}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(
            t.contains("Timed out after") && t.contains("last state: no match"),
            "{t}"
        );

        // enabled / value states.
        let mut el = mk("entry", "Name", "/n");
        el.value = Some("x.odt".into());
        el.enabled = false;
        let map = ElementMap::from_elements(vec![el]);
        let mut srv = fake_server(vec![map]);
        let ok = call(
            &mut srv,
            "desktop_wait_for",
            json!({"target": {"role": "in"}, "state": "value", "value": ".odt", "observe": "none"}),
        )
        .await;
        assert!(ok["isError"].is_null(), "{ok}");
        let bad = call(
            &mut srv,
            "desktop_wait_for",
            json!({"target": {"role": "in"}, "state": "enabled", "timeout_ms": 0, "observe": "none"}),
        )
        .await;
        assert_eq!(bad["isError"], true);

        // Window waits use the window list only (DummyBackend: class `test`, focused).
        let mut srv = fake_server(vec![]);
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"window": {"class": "TEST"}, "state": "focused", "observe": "none"}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"window": {"title": "Save As"}, "state": "disappears", "observe": "none"}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"window": {"title": "Save As"}, "timeout_ms": 150, "observe": "none"}),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(
            text_of(&r).contains("no matching window"),
            "{}",
            text_of(&r)
        );
        // Invalid specs.
        for bad in [
            json!({}),
            json!({"window": {"class": "x"}, "target": {"name": "y"}}),
            json!({"window": {"class": "x"}, "state": "enabled"}),
            json!({"target": {"name": "y"}, "state": "value"}),
            json!({"target": {"name": "y"}, "state": "bogus"}),
        ] {
            assert_eq!(
                call(&mut srv, "desktop_wait_for", bad).await["isError"],
                true
            );
        }
    }

    #[tokio::test]
    async fn wait_for_is_allowed_read_only_and_in_workspace_guard() {
        let mut srv =
            McpServer::with_state_dir(Box::new(DummyBackend), true, temp_state_dir("wf-ro"));
        srv.set_allowed_workspaces(vec!["9".into()]);
        let r = call(
            &mut srv,
            "desktop_wait_for",
            json!({"window": {"class": "test"}, "observe": "none"}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
    }

    #[tokio::test]
    async fn batch_expect_disappears_on_a_target_that_never_matched_fails() {
        // A dialog title given as `target` matches no element: `disappears` must not pass.
        let mut srv = fake_server(vec![dialog_map()]);
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({"observe": "none", "actions": [
                {"tool": "desktop_wait", "args": {"ms": 1},
                 "expect": {"target": {"name": "No Such Dialog"}, "state": "disappears"}}
            ]}),
        )
        .await;
        assert_eq!(r["isError"], true, "{r}");
        let t = text_of(&r);
        assert!(
            t.contains("already true before the action") && t.contains("window:"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn batch_expect_met_failed_and_absent() {
        // expect met on a window condition (DummyBackend window class `test`).
        let mut srv = fake_server(vec![dialog_map()]);
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({"observe": "none", "actions": [
                {"tool": "desktop_wait", "args": {"ms": 1}, "expect": {"window": {"class": "test"}}},
                {"tool": "desktop_wait_for", "args": {"target": {"name": "Filter"}, "observe": "none"}},
                {"tool": "desktop_wait", "args": {"ms": 1}}
            ]}),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        let t = text_of(&r);
        assert!(t.contains("1. desktop_wait: Waited 1ms [expect ok"), "{t}");
        assert!(t.contains("2. desktop_wait_for: Condition met"), "{t}");
        assert!(t.contains("3. desktop_wait: Waited 1ms\n"), "{t}");

        // expect failed: stops, reports step, expectation, last state, completed steps.
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({"observe": "none", "actions": [
                {"tool": "desktop_wait", "args": {"ms": 1}},
                {"tool": "desktop_wait", "args": {"ms": 1},
                 "expect": {"target": {"name": "Ghost"}, "timeout_ms": 200}},
                {"tool": "desktop_wait", "args": {"ms": 1}}
            ]}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(t.contains("stopped at action 2"), "{t}");
        assert!(t.contains("expect failed") && t.contains("Ghost"), "{t}");
        assert!(t.contains("last state: no match"), "{t}");
        assert!(t.contains("1. desktop_wait: Waited 1ms"), "{t}");
        assert!(
            t.contains("2. desktop_wait: Waited 1ms [expect FAILED]"),
            "{t}"
        );
        assert!(!t.contains("3. desktop_wait"), "{t}");

        // stop_on_error=false: continue past the failed expect and unknown tool, fail at the end.
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({"observe": "none", "stop_on_error": false, "actions": [
                {"tool": "desktop_wait", "args": {"ms": 1},
                 "expect": {"target": {"name": "Ghost"}, "timeout_ms": 0}},
                {"tool": "desktop_nope"},
                {"tool": "desktop_wait", "args": {"ms": 1}}
            ]}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(t.contains("2 failed action(s)"), "{t}");
        assert!(t.contains("3. desktop_wait: Waited 1ms"), "{t}");

        // A malformed expect fails before the action runs.
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({"observe": "none", "actions": [
                {"tool": "desktop_wait", "args": {"ms": 1}, "expect": {"state": "bogus"}}
            ]}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(
            t.contains("invalid `expect`") && !t.contains("Waited"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn lock_screen_guard_blocks_mutating_tools_and_batch_but_allows_reads() {
        use crate::session_lock::{LOCKED_MESSAGE, LockProbe, LockState, StaticLockProbe};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Locked -> mutating tools blocked with exact message; read-only tools allowed.
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), false);
        srv.set_lock_guard(SessionLockGuard::with_probe(
            Arc::new(StaticLockProbe(LockState::Locked)),
            Duration::ZERO,
        ));
        for (tool, args) in [
            (
                "desktop_press",
                json!({ "x": 1, "y": 1, "observe": "none" }),
            ),
            ("desktop_type", json!({ "text": "abc", "observe": "none" })),
            (
                "desktop_focus",
                json!({ "window_id": "0x1", "observe": "none" }),
            ),
        ] {
            let r = call(&mut srv, tool, args).await;
            assert_eq!(r["isError"], true, "{tool} should be blocked");
            assert!(
                text_of(&r).contains(LOCKED_MESSAGE),
                "{tool}: {}",
                text_of(&r)
            );
        }
        // Read-only tools stay allowed while locked.
        let r = call(&mut srv, "desktop_list_windows", json!({})).await;
        assert!(r.get("isError").is_none(), "{r}");
        let r = call(&mut srv, "desktop_wait", json!({ "ms": 1 })).await;
        assert!(r.get("isError").is_none(), "{r}");

        // 2. Unlocked and Unknown -> mutating gate passes.
        for state in [LockState::Unlocked, LockState::Unknown] {
            srv.set_lock_guard(SessionLockGuard::with_probe(
                Arc::new(StaticLockProbe(state)),
                Duration::ZERO,
            ));
            let r = call(
                &mut srv,
                "desktop_focus",
                json!({ "window_id": "0x1", "observe": "none" }),
            )
            .await;
            assert!(r.get("isError").is_none(), "state={state:?}: {r}");
        }

        // 3. Batch stops at the first mutating action once locked (including mid-batch lock).
        struct FlipAfterFirstCheck {
            locked: AtomicBool,
        }
        #[async_trait::async_trait]
        impl LockProbe for FlipAfterFirstCheck {
            async fn probe(&self) -> LockState {
                if self.locked.swap(true, Ordering::SeqCst) {
                    LockState::Locked
                } else {
                    LockState::Unlocked
                }
            }
        }
        srv.set_lock_guard(SessionLockGuard::with_probe(
            Arc::new(FlipAfterFirstCheck {
                locked: AtomicBool::new(false),
            }),
            Duration::ZERO,
        ));
        let r = call(
            &mut srv,
            "desktop_batch",
            json!({
                "observe": "none",
                "step_delay_ms": 0,
                "actions": [
                    { "tool": "desktop_wait", "args": { "ms": 1 } },
                    { "tool": "desktop_focus", "args": { "window_id": "0x1" } },
                    { "tool": "desktop_press", "args": { "x": 1, "y": 1 } },
                    { "tool": "desktop_wait", "args": { "ms": 1 } }
                ]
            }),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(
            t.contains("action 3") && t.contains(LOCKED_MESSAGE),
            "expected stop at action 3 with locked message, got: {t}"
        );
        assert!(
            t.contains("1. desktop_wait") && t.contains("2. desktop_focus"),
            "{t}"
        );
        assert!(!t.contains("4. desktop_wait"), "{t}");
    }

    #[tokio::test]
    async fn desktop_zoom_crops_clamps_scales_and_maps_screenshot_space() {
        use std::sync::{Arc, Mutex};

        struct ZoomBackend {
            screen: RgbImage,
            last_rect: Arc<Mutex<Option<Option<Rect>>>>,
        }

        #[async_trait]
        impl CompositorBackend for ZoomBackend {
            fn name(&self) -> &'static str {
                "zoom-fake"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                Ok(vec![win("0x1", "app", "1", true)])
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                Ok(())
            }
            async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
                *self.last_rect.lock().unwrap() = Some(region);
                let r = region
                    .unwrap_or_else(|| Rect::new(0, 0, self.screen.width(), self.screen.height()));
                let mut out = RgbImage::new(r.width, r.height);
                for dy in 0..r.height {
                    for dx in 0..r.width {
                        let px = self.screen.get_pixel((r.x as u32) + dx, (r.y as u32) + dy);
                        out.put_pixel(dx, dy, *px);
                    }
                }
                Ok(out)
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, self.screen.width(), self.screen.height()))
            }
        }

        let mut screen = RgbImage::new(200, 100);
        for y in 0..100u32 {
            for x in 0..200u32 {
                screen.put_pixel(x, y, image::Rgb([x as u8, y as u8, 42]));
            }
        }
        let last_rect = Arc::new(Mutex::new(None));
        // Read-only + workspace guard + locked session: desktop_zoom must still work.
        let mut srv = McpServer::with_backend(
            Box::new(ZoomBackend {
                screen,
                last_rect: last_rect.clone(),
            }),
            true,
        );
        srv.set_allowed_workspaces(vec!["9".into()]);
        srv.set_lock_guard(SessionLockGuard::with_probe(
            Arc::new(crate::session_lock::StaticLockProbe(
                crate::session_lock::LockState::Locked,
            )),
            Duration::ZERO,
        ));

        // 1. Native PNG crop in screen coordinates.
        let r = call(
            &mut srv,
            "desktop_zoom",
            json!({ "x": 10, "y": 20, "width": 30, "height": 15, "format": "png" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(
            *last_rect.lock().unwrap(),
            Some(Some(Rect::new(10, 20, 30, 15)))
        );
        assert!(
            text_of(&r).contains("screen=10,20 30x15"),
            "{}",
            text_of(&r)
        );
        assert_eq!(r["content"][1]["mimeType"], "image/png");
        let raw = BASE64
            .decode(r["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let decoded = image::load_from_memory(&raw).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (30, 15));
        assert_eq!(decoded.get_pixel(0, 0).0, [10, 20, 42]);
        assert_eq!(decoded.get_pixel(29, 14).0, [39, 34, 42]);

        // 2. Clamping to desktop bounds (both negative origin and past far edge).
        let r = call(
            &mut srv,
            "desktop_zoom",
            json!({ "x": -10, "y": 80, "width": 50, "height": 50, "format": "png" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(
            *last_rect.lock().unwrap(),
            Some(Some(Rect::new(0, 80, 40, 20)))
        );

        // 3. Nearest-neighbour upscale x3.
        let r = call(
            &mut srv,
            "desktop_zoom",
            json!({ "x": 5, "y": 6, "width": 4, "height": 3, "scale": 3, "format": "png" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        let raw = BASE64
            .decode(r["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let decoded = image::load_from_memory(&raw).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (12, 9));
        for dy in 0..3u32 {
            for dx in 0..3u32 {
                assert_eq!(decoded.get_pixel(dx, dy).0, [5, 6, 42]);
                assert_eq!(decoded.get_pixel(9 + dx, 6 + dy).0, [8, 8, 42]);
            }
        }

        // 4. max_width downscales the scaled output.
        let r = call(
            &mut srv,
            "desktop_zoom",
            json!({ "x": 0, "y": 0, "width": 80, "height": 40, "scale": 2, "max_width": 100, "format": "png" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        let raw = BASE64
            .decode(r["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let decoded = image::load_from_memory(&raw).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (100, 50));

        // 5. Screenshot coordinate mapping: error before snapshot, mapped after, and keeps last_shot.
        let err = call(
            &mut srv,
            "desktop_zoom",
            json!({ "x": 10, "y": 5, "width": 20, "height": 10, "coord_space": "screenshot" }),
        )
        .await;
        assert_eq!(err["isError"], true);
        assert!(
            text_of(&err).contains("desktop_snapshot"),
            "{}",
            text_of(&err)
        );

        let shot = shot_transform(Rect::new(20, 10, 160, 80), 80, 40);
        srv.session.last_shot = Some(shot);
        let r = call(
            &mut srv,
            "desktop_zoom",
            json!({ "x": 10, "y": 5, "width": 20, "height": 10, "coord_space": "screenshot", "format": "png" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(
            *last_rect.lock().unwrap(),
            Some(Some(Rect::new(40, 20, 40, 20)))
        );
        // Zoom must not overwrite last_shot.
        assert_eq!(srv.session.last_shot, Some(shot));

        // 6. Invalid / empty / out-of-bounds inputs fail cleanly.
        for bad in [
            json!({ "x": 0, "y": 0, "width": 0, "height": 10 }),
            json!({ "x": 0, "y": 0, "width": 10, "height": -1 }),
            json!({ "x": 300, "y": 0, "width": 10, "height": 10 }),
            json!({ "x": 0, "y": 0, "width": 10, "height": 10, "scale": 4 }),
            json!({ "x": 0, "y": 0, "width": 10, "height": 10, "coord_space": "bogus" }),
        ] {
            let r = call(&mut srv, "desktop_zoom", bad).await;
            assert_eq!(r["isError"], true, "{r}");
        }
    }

    #[tokio::test]
    async fn pixel_captures_refuse_windows_on_hidden_workspaces() {
        use std::sync::{Arc, Mutex};

        struct VisBackend {
            windows: Vec<WindowInfo>,
            visible: Option<Vec<String>>,
            captures: Arc<Mutex<u32>>,
        }

        #[async_trait]
        impl CompositorBackend for VisBackend {
            fn name(&self) -> &'static str {
                "vis-fake"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                Ok(self.windows.clone())
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                Ok(())
            }
            async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
                *self.captures.lock().unwrap() += 1;
                let r = region.unwrap_or_else(|| Rect::new(0, 0, 1920, 1080));
                Ok(RgbImage::new(r.width, r.height))
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, 1920, 1080))
            }
            async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
                Ok(self.visible.clone())
            }
        }

        let shown = win("0x1", "kitty", "3", true);
        let mut hidden = win("0x9", "calc", "9", false);
        hidden.rect = Rect::new(610, 232, 700, 616);
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                   5\t1\t1\t1\t1\t1\t20\t10\t38\t16\t92.0\tFile\n";
        let mk_srv = |visible: Option<Vec<String>>, captures: Arc<Mutex<u32>>| {
            let srv = McpServer::with_backend(
                Box::new(VisBackend {
                    windows: vec![shown.clone(), hidden.clone()],
                    visible,
                    captures,
                }),
                true,
            );
            srv.daemon.set_fake_ocr_tsv(Some(tsv.to_string()));
            srv
        };

        // Hidden workspace: refused before any capture, with a useful reason.
        let captures = Arc::new(Mutex::new(0));
        let mut srv = mk_srv(Some(vec!["3".into()]), captures.clone());
        let r = call(&mut srv, "desktop_ocr", json!({ "window_id": "0x9" })).await;
        assert_eq!(r["isError"], true, "{r}");
        let t = text_of(&r);
        assert!(
            t.contains("workspace 9") && t.contains("desktop_focus"),
            "{t}"
        );
        assert_eq!(*captures.lock().unwrap(), 0);

        // Visible workspace: works.
        let r = call(&mut srv, "desktop_ocr", json!({ "window_id": "0x1" })).await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(*captures.lock().unwrap(), 1);

        // Visibility unknown (backend can't tell): not blocked.
        let captures = Arc::new(Mutex::new(0));
        let mut srv = mk_srv(None, captures.clone());
        let r = call(&mut srv, "desktop_ocr", json!({ "window_id": "0x9" })).await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(*captures.lock().unwrap(), 1);

        // The shared decision helper.
        let vis = vec!["2".to_string(), "special:scratch".to_string()];
        assert!(offscreen_reason(&hidden, Some(&vis)).is_some());
        assert!(offscreen_reason(&hidden, None).is_none());
        let mut on2 = hidden.clone();
        on2.workspace = "2".into();
        assert!(offscreen_reason(&on2, Some(&vis)).is_none());
    }

    #[tokio::test]
    async fn desktop_ocr_defaults_to_focused_window_maps_coords_and_allows_read_only() {
        use std::sync::{Arc, Mutex};

        struct OcrBackend {
            windows: Vec<WindowInfo>,
            last_rect: Arc<Mutex<Option<Option<Rect>>>>,
        }

        #[async_trait]
        impl CompositorBackend for OcrBackend {
            fn name(&self) -> &'static str {
                "ocr-fake"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                Ok(self.windows.clone())
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                Ok(())
            }
            async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
                *self.last_rect.lock().unwrap() = Some(region);
                let r = region.unwrap_or_else(|| Rect::new(0, 0, 1920, 1080));
                Ok(RgbImage::new(r.width, r.height))
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, 1920, 1080))
            }
        }

        let mut focused = win("0x1", "logisim", "1", true);
        focused.rect = Rect::new(100, 30, 800, 600);
        let last_rect = Arc::new(Mutex::new(None));
        let mut srv = McpServer::with_backend(
            Box::new(OcrBackend {
                windows: vec![focused],
                last_rect: last_rect.clone(),
            }),
            true,
        );
        srv.set_allowed_workspaces(vec!["9".into()]);
        srv.set_lock_guard(SessionLockGuard::with_probe(
            Arc::new(crate::session_lock::StaticLockProbe(
                crate::session_lock::LockState::Locked,
            )),
            Duration::ZERO,
        ));
        srv.daemon.set_fake_ocr_tsv(Some(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
             5\t1\t1\t1\t1\t1\t20\t10\t38\t16\t92.0\tFile\n\
             5\t1\t2\t1\t1\t1\t50\t80\t40\t16\t45.0\tLowConf\n"
                .to_string(),
        ));

        // 1. Default captures the focused window rect (not full screen) and maps to screen coords.
        let r = call(&mut srv, "desktop_ocr", json!({})).await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(
            *last_rect.lock().unwrap(),
            Some(Some(Rect::new(100, 30, 800, 600)))
        );
        let t = text_of(&r);
        assert!(t.contains("screen=100,30 800x600"), "{t}");
        assert!(t.contains("o1 \"File\" @120,40 38x16"), "{t}");
        assert!(!t.contains("LowConf"), "{t}");

        // 2. Lowering min_conf includes LowConf.
        let r = call(&mut srv, "desktop_ocr", json!({ "min_conf": 40 })).await;
        assert!(r["isError"].is_null(), "{r}");
        assert!(text_of(&r).contains("o2 \"LowConf\" @150,110 40x16"));

        // 3. Explicit region with coord_space="screenshot" maps through last_shot.
        srv.session.last_shot = Some(shot_transform(Rect::new(200, 100, 400, 300), 200, 150));
        let r = call(
            &mut srv,
            "desktop_ocr",
            json!({
                "region": { "x": 10, "y": 20, "width": 50, "height": 40 },
                "coord_space": "screenshot"
            }),
        )
        .await;
        assert!(r["isError"].is_null(), "{r}");
        assert_eq!(
            *last_rect.lock().unwrap(),
            Some(Some(Rect::new(220, 140, 100, 80)))
        );
        assert!(
            text_of(&r).contains("o1 \"File\" @240,150 38x16"),
            "{}",
            text_of(&r)
        );

        // 4. Invalid min_conf is rejected.
        let bad = call(&mut srv, "desktop_ocr", json!({ "min_conf": 150 })).await;
        assert_eq!(bad["isError"], true);
    }

    async fn call_session(sess: &mut ClientSession, name: &str, args: Value) -> Value {
        sess.handle_request(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .await
        .unwrap()["result"]
            .clone()
    }

    #[tokio::test]
    async fn sessions_isolate_element_ids_diff_baselines_and_reject_foreign_ids() {
        let dir = temp_state_dir("session-iso");
        let daemon = SharedDaemon::with_state_dir(Box::new(DummyBackend), false, dir.clone());
        let map_a1 = ElementMap::from_elements(vec![
            mk("push button", "Alpha", "/app/a"),
            mk("push button", "Beta", "/app/b"),
        ]);
        let map_b1 = ElementMap::from_elements(vec![mk("push button", "Gamma", "/app/g")]);
        let map_a2 = ElementMap::from_elements(vec![
            mk("push button", "Alpha", "/app/a"),
            mk("push button", "BetaRenamed", "/app/b"),
        ]);
        daemon.set_fake_walks(vec![map_a1, map_b1, map_a2]);

        let mut sess_a = ClientSession::new(Arc::clone(&daemon), "saathi");
        let mut sess_b = ClientSession::new(Arc::clone(&daemon), "claude-code");

        // Session A snapshots -> gets e1=Alpha, e2=Beta.
        let snap_a1 = call_session(&mut sess_a, "desktop_snapshot", json!({})).await;
        assert!(snap_a1["isError"].is_null(), "{snap_a1}");
        let ta1 = text_of(&snap_a1);
        assert!(
            ta1.contains("e1 btn Alpha") && ta1.contains("e2 btn Beta"),
            "{ta1}"
        );

        // Session B snapshots independently -> gets its own e1=Gamma without resetting Session A!
        let snap_b1 = call_session(&mut sess_b, "desktop_snapshot", json!({})).await;
        assert!(snap_b1["isError"].is_null(), "{snap_b1}");
        let tb1 = text_of(&snap_b1);
        assert!(
            tb1.contains("e1 btn Gamma") && !tb1.contains("Alpha"),
            "{tb1}"
        );

        // Element ID `e2` from Session A does not exist in Session B -> frozen `Unknown element:` prefix.
        let cross = call_session(
            &mut sess_b,
            "desktop_get_text",
            json!({ "element_id": "e2" }),
        )
        .await;
        assert_eq!(cross["isError"], true);
        assert!(
            text_of(&cross).starts_with("Unknown element:"),
            "expected `Unknown element:` prefix, got: {}",
            text_of(&cross)
        );

        // Session A snapshots again -> keeps e1/e2 stable and diffs against Session A's baseline (not B's).
        let snap_a2 =
            call_session(&mut sess_a, "desktop_snapshot", json!({ "mode": "diff" })).await;
        assert!(snap_a2["isError"].is_null(), "{snap_a2}");
        let ta2 = text_of(&snap_a2);
        assert!(
            ta2.contains("~ e2 btn BetaRenamed") && !ta2.contains("Gamma"),
            "Session A diff baseline should be isolated from Session B, got:\n{ta2}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn client_name_from_initialize_is_published_to_state_file() {
        let dir = temp_state_dir("client-attr");
        let daemon = SharedDaemon::with_state_dir(Box::new(DummyBackend), false, dir.clone());
        daemon.enable_activity(false);

        let mut sess = ClientSession::new(Arc::clone(&daemon), "socket-client");
        sess.handle_request(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "saathi", "version": "0.1.0" }
            }
        }))
        .await
        .unwrap();
        assert_eq!(sess.client_name(), "saathi");

        let _ = call_session(
            &mut sess,
            "desktop_focus",
            json!({ "window_id": "0x1", "observe": "none" }),
        )
        .await;
        let agg = activity::aggregate(&dir);
        assert_eq!(agg.client, "saathi");
        assert_eq!(activity::status_line(&agg), "saathi controlling (test)");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn input_lock_serializes_mutations_and_batches_while_reads_run_concurrently() {
        use std::sync::atomic::AtomicUsize;

        struct ConcurrencyBackend {
            active_focus: Arc<AtomicUsize>,
            max_focus: Arc<AtomicUsize>,
            active_reads: Arc<AtomicUsize>,
            max_reads: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl CompositorBackend for ConcurrencyBackend {
            fn name(&self) -> &'static str {
                "concurrency-fake"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                let cur = self.active_reads.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_reads.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                self.active_reads.fetch_sub(1, Ordering::SeqCst);
                Ok(vec![win("0x1", "app", "1", true)])
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                let cur = self.active_focus.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_focus.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                self.active_focus.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
            async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
                Ok(RgbImage::new(4, 4))
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, 1920, 1080))
            }
        }

        let active_focus = Arc::new(AtomicUsize::new(0));
        let max_focus = Arc::new(AtomicUsize::new(0));
        let active_reads = Arc::new(AtomicUsize::new(0));
        let max_reads = Arc::new(AtomicUsize::new(0));
        let dir = temp_state_dir("input-lock");
        let daemon = SharedDaemon::with_state_dir(
            Box::new(ConcurrencyBackend {
                active_focus: Arc::clone(&active_focus),
                max_focus: Arc::clone(&max_focus),
                active_reads: Arc::clone(&active_reads),
                max_reads: Arc::clone(&max_reads),
            }),
            false,
            dir.clone(),
        );

        // 1. Concurrent read-only calls DO run in parallel (max_reads >= 2).
        let mut r1 = ClientSession::new(Arc::clone(&daemon), "r1");
        let mut r2 = ClientSession::new(Arc::clone(&daemon), "r2");
        let (res1, res2) = tokio::join!(
            call_session(&mut r1, "desktop_list_windows", json!({})),
            call_session(&mut r2, "desktop_list_windows", json!({})),
        );
        assert!(res1["isError"].is_null() && res2["isError"].is_null());
        assert!(
            max_reads.load(Ordering::SeqCst) >= 2,
            "expected concurrent reads, got max_reads={}",
            max_reads.load(Ordering::SeqCst)
        );

        // 2. Concurrent mutating tool + desktop_batch serialize strictly on input_lock (max_focus == 1),
        // even across multiple steps + step_delay_ms inside the batch.
        let mut m1 = ClientSession::new(Arc::clone(&daemon), "m1");
        let mut m2 = ClientSession::new(Arc::clone(&daemon), "m2");
        let (b_res, f_res) = tokio::join!(
            call_session(
                &mut m1,
                "desktop_batch",
                json!({
                    "observe": "none",
                    "step_delay_ms": 25,
                    "actions": [
                        { "tool": "desktop_focus", "args": { "window_id": "0x1" } },
                        { "tool": "desktop_focus", "args": { "window_id": "0x1" } }
                    ]
                })
            ),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                call_session(
                    &mut m2,
                    "desktop_focus",
                    json!({ "window_id": "0x1", "observe": "none" }),
                )
                .await
            }
        );
        assert!(b_res["isError"].is_null(), "{b_res}");
        assert!(f_res["isError"].is_null(), "{f_res}");
        assert_eq!(
            max_focus.load(Ordering::SeqCst),
            1,
            "mutating calls must never overlap under input_lock"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unix_socket_enforces_32_session_cap_and_recovers_on_close() {
        let dir = temp_state_dir("sock-cap");
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("test.sock");
        let daemon = SharedDaemon::with_state_dir(Box::new(DummyBackend), false, dir.clone());
        let daemon_bg = Arc::clone(&daemon);
        let sock_bg = sock.clone();
        let server_task = tokio::spawn(async move {
            let _ = daemon_bg.run_unix_socket(&sock_bg).await;
        });

        // Wait for socket bind.
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sock.exists(), "socket did not appear");

        // Open 32 concurrent warm sessions and verify each responds to `ping`.
        let mut clients = Vec::with_capacity(MAX_CONCURRENT_SESSIONS);
        for i in 0..MAX_CONCURRENT_SESSIONS {
            let stream = UnixStream::connect(&sock).await.unwrap();
            let (rd, mut wr) = stream.into_split();
            let mut reader = BufReader::new(rd);
            let req = format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"ping\"}}\n");
            wr.write_all(req.as_bytes()).await.unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["id"], i);
            clients.push((reader, wr));
        }

        // The 33rd session must receive `Too many sessions` and then see EOF.
        let extra = UnixStream::connect(&sock).await.unwrap();
        let mut extra_reader = BufReader::new(extra);
        let mut line = String::new();
        let n = extra_reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "expected Too many sessions JSON-RPC error line");
        let err_val: Value = serde_json::from_str(&line).unwrap();
        assert!(
            err_val["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Too many sessions"),
            "{err_val}"
        );
        let mut eof = String::new();
        assert_eq!(
            extra_reader.read_line(&mut eof).await.unwrap(),
            0,
            "connection 33 must close after sending Too many sessions"
        );

        // Dropping one active client frees a slot for a new connection.
        clients.pop();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let recovered = UnixStream::connect(&sock).await.unwrap();
        let (rd, mut wr) = recovered.into_split();
        let mut reader = BufReader::new(rd);
        wr.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut pong = String::new();
        reader.read_line(&mut pong).await.unwrap();
        let pong_val: Value = serde_json::from_str(&pong).unwrap();
        assert_eq!(pong_val["id"], 99);

        drop(clients);
        server_task.abort();
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn partial_line_timeout_triggers_only_after_first_byte_not_while_idle() {
        let (client, server) = UnixStream::pair().unwrap();
        let (srv_rd, _srv_wr) = server.into_split();
        let mut reader = BufReader::new(srv_rd);
        let mut buf = Vec::new();
        let (mut cli_rd, mut cli_wr) = client.into_split();
        let _ = &mut cli_rd;

        let read_task = tokio::spawn(async move {
            read_bounded_line_with_partial_timeout(
                &mut reader,
                &mut buf,
                MAX_JSON_RPC_LINE_BYTES,
                Some(PARTIAL_LINE_TIMEOUT),
            )
            .await
        });

        // 1. Sit completely idle for 120 seconds (well past the old 30s timeout and 10s partial timeout).
        tokio::time::advance(Duration::from_secs(120)).await;
        tokio::task::yield_now().await;
        assert!(
            !read_task.is_finished(),
            "idle warm connection must not time out before any byte arrives"
        );

        // 2. Send partial bytes without `\n`; after 10s the read must fail with a timeout.
        cli_wr.write_all(b"{\"jsonrpc\":\"2.0\",").await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(!read_task.is_finished(), "must not time out at 5s");

        tokio::time::advance(Duration::from_secs(6)).await;
        let res = read_task.await.unwrap();
        assert!(res.is_err(), "expected partial-line timeout after 10s");
    }

    #[tokio::test]
    async fn desktop_press_chooses_action_by_name_and_uses_selection_fallback() {
        let dir = temp_state_dir("press-actions");
        let daemon = SharedDaemon::with_state_dir(Box::new(DummyBackend), false, dir.clone());
        let map = ElementMap::from_elements(vec![
            mk("push button", "Save", "/btn"),
            mk("list item", "Row 2", "/row2"),
        ]);
        daemon.set_fake_walks(vec![map]);

        let mut fake = FakeAtspi::default();
        // Action 0 is `showMenu`, action 1 is `toggle`, action 2 is `click` -> must NOT run DoAction(0)!
        fake.nodes.insert(
            "/btn".into(),
            FakeAtspiNode {
                actions: vec!["showMenu".into(), "toggle".into(), "Click".into()],
                action_succeeds: true,
                ..Default::default()
            },
        );
        // List item has no actions, but its parent implements `Selection`.
        fake.nodes.insert(
            "/row2".into(),
            FakeAtspiNode {
                actions: vec![],
                action_succeeds: false,
                parent_selection: true,
                ..Default::default()
            },
        );
        daemon.set_fake_atspi(fake);

        let mut sess = ClientSession::new(Arc::clone(&daemon), "saathi");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;

        // 1. Default `desktop_press` picks `Click` (index 2) over `showMenu` (index 0) and `toggle` (index 1).
        let r1 = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e1", "observe": "none" }),
        )
        .await;
        assert!(r1["isError"].is_null(), "{r1}");
        assert!(
            text_of(&r1).contains("AT-SPI action `Click`"),
            "{}",
            text_of(&r1)
        );

        // 2. Explicit `action` matches case-insensitively (`showmenu` -> index 0).
        let r2 = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e1", "action": "SHOWMENU", "observe": "none" }),
        )
        .await;
        assert!(r2["isError"].is_null(), "{r2}");
        assert!(
            text_of(&r2).contains("AT-SPI action `showMenu`"),
            "{}",
            text_of(&r2)
        );

        // 3. Explicit unknown `action` fails listing available action names.
        let r3 = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e1", "action": "bogus", "observe": "none" }),
        )
        .await;
        assert_eq!(r3["isError"], true);
        assert!(
            text_of(&r3).contains("showMenu, toggle, Click"),
            "{}",
            text_of(&r3)
        );

        // 4. List item with no actions falls back to `Selection.SelectChild`.
        let r4 = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e2", "observe": "none" }),
        )
        .await;
        assert!(r4["isError"].is_null(), "{r4}");
        assert!(
            text_of(&r4).contains("Selection.SelectChild"),
            "{}",
            text_of(&r4)
        );

        assert_eq!(
            daemon.fake_atspi_log(),
            vec![
                "action:/btn:2:Click",
                "action:/btn:0:showMenu",
                "select_child:/row2"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- pointer:false (background input) ----

    struct TwoWsBackend;

    #[async_trait]
    impl CompositorBackend for TwoWsBackend {
        fn name(&self) -> &'static str {
            "two-ws"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(vec![
                win("0x1", "allowed-app", "9", false),
                win("0x2", "other-app", "1", true),
            ])
        }
        async fn focus_window(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
    }

    fn bg_daemon(
        tag: &str,
        backend: Box<dyn CompositorBackend>,
        read_only: bool,
    ) -> (Arc<SharedDaemon>, PathBuf) {
        let dir = temp_state_dir(tag);
        let daemon = SharedDaemon::with_state_dir(backend, read_only, dir.clone());
        let map = ElementMap::from_elements(vec![
            mk("push button", "NoActions", "/plain"),
            mk("entry", "Name", "/entry"),
            mk("password text", "Secret", "/pw"),
            mk("push button", "Go", "/go"),
        ]);
        daemon.set_fake_walks(vec![map]);
        let mut fake = FakeAtspi::default();
        fake.nodes.insert("/plain".into(), FakeAtspiNode::default());
        fake.nodes.insert(
            "/entry".into(),
            FakeAtspiNode {
                grab_focus: true,
                editable: true,
                ..Default::default()
            },
        );
        fake.nodes.insert(
            "/pw".into(),
            FakeAtspiNode {
                grab_focus: true,
                editable: true,
                ..Default::default()
            },
        );
        fake.nodes.insert(
            "/go".into(),
            FakeAtspiNode {
                actions: vec!["click".into()],
                action_succeeds: true,
                ..Default::default()
            },
        );
        daemon.set_fake_atspi(fake);
        (daemon, dir)
    }

    #[tokio::test]
    async fn pointer_false_refuses_missing_interface_and_passwords_without_input() {
        let (daemon, dir) = bg_daemon("bg-refuse", Box::new(DummyBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;

        for (tool, args) in [
            (
                "desktop_press",
                json!({ "element_id": "e1", "pointer": false }),
            ),
            (
                "desktop_focus",
                json!({ "element_id": "e1", "pointer": false }),
            ),
            (
                "desktop_type",
                json!({ "element_id": "e1", "pointer": false, "text": "x" }),
            ),
            (
                "desktop_type",
                json!({ "element_id": "e3", "pointer": false, "text": "hunter2", "replace": true }),
            ),
        ] {
            let mut a = args.clone();
            a["observe"] = json!("none");
            let r = call_session(&mut sess, tool, a).await;
            assert_eq!(r["isError"], true, "{tool}: {r}");
            assert!(
                text_of(&r).starts_with("pointer:false refused:"),
                "{tool}: {}",
                text_of(&r)
            );
        }
        // Nothing was written, and no uinput device was ever created.
        assert!(
            daemon.fake_atspi_log().is_empty(),
            "{:?}",
            daemon.fake_atspi_log()
        );
        assert!(daemon.input_lock.read().await.uinput.is_none());
        let pw = call_session(
            &mut sess,
            "desktop_type",
            json!({ "element_id": "e3", "pointer": false, "text": "x", "observe": "none" }),
        )
        .await;
        assert!(text_of(&pw).contains("password"), "{}", text_of(&pw));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pointer_false_uses_atspi_press_focus_and_editable_text() {
        let (daemon, dir) = bg_daemon("bg-ok", Box::new(DummyBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;
        for (tool, args) in [
            (
                "desktop_press",
                json!({ "element_id": "e4", "pointer": false }),
            ),
            (
                "desktop_focus",
                json!({ "element_id": "e2", "pointer": false }),
            ),
            (
                "desktop_type",
                json!({ "element_id": "e2", "pointer": false, "text": "ab" }),
            ),
            (
                "desktop_type",
                json!({ "target": { "name": "Name", "role": "entry" }, "pointer": false, "text": "cd", "replace": true }),
            ),
        ] {
            let mut a = args.clone();
            a["observe"] = json!("none");
            a["action_settle_ms"] = json!(0);
            let r = call_session(&mut sess, tool, a).await;
            assert!(r["isError"].is_null(), "{tool}: {}", text_of(&r));
        }
        assert_eq!(
            daemon.fake_atspi_log(),
            vec![
                "action:/go:0:click",
                "grab_focus:/entry",
                "insert_text:/entry:ab",
                "set_text:/entry:cd"
            ]
        );
        assert!(daemon.input_lock.read().await.uinput.is_none());
        // Background input shows as controlling.
        assert_eq!(
            activity::classify_tool("desktop_press", &json!({ "pointer": false })),
            Some(activity::Activity::Controlling)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scroll_shift_is_the_median_of_moved_elements() {
        let before: HashMap<String, i32> = [("hdr", 10), ("a", 300), ("b", 400), ("c", 500)]
            .iter()
            .map(|(k, y)| ((*k).to_string(), *y))
            .collect();
        let after: Vec<(String, i32)> = [("hdr", 10), ("b", 280), ("c", 380), ("d", 480)]
            .iter()
            .map(|(k, y)| ((*k).to_string(), *y))
            .collect();
        let s = describe_scroll_shift(&before, &after);
        assert!(s.contains("~120 px up"), "{s}");
        let same: Vec<(String, i32)> = before.iter().map(|(k, y)| (k.clone(), *y)).collect();
        assert!(describe_scroll_shift(&before, &same).contains("did not move"));
        let new: Vec<(String, i32)> = vec![("z".to_string(), 5)];
        assert!(describe_scroll_shift(&before, &new).contains("unknown"));
        // Only the fixed header stayed: the rows all scrolled out of view.
        let far: Vec<(String, i32)> = vec![("hdr".to_string(), 10), ("x".to_string(), 300)];
        assert!(describe_scroll_shift(&before, &far).contains("more than the visible area"));
    }

    #[test]
    fn only_new_windows_of_the_target_app_on_other_workspaces_are_rehomed() {
        let mut target = win("0x9", "vlc", "9", false);
        target.pid = Some(42);
        let mut mine_old = win("0x8", "vlc", "2", false);
        mine_old.pid = Some(42);
        let mut popup = win("0x7", "vlc", "2", true);
        popup.pid = Some(42);
        let mut popup_same_ws = win("0x6", "vlc", "9", false);
        popup_same_ws.pid = Some(42);
        let mut user = win("0x5", "kitty", "2", false);
        user.pid = Some(7);
        let before = vec![target.clone(), mine_old.clone(), user.clone()];
        let after = vec![target, mine_old, popup, popup_same_ws, user];
        let ids: Vec<&str> = windows_to_rehome("0x9", &before, &after)
            .iter()
            .map(|w| w.id.as_str())
            .collect();
        assert_eq!(ids, vec!["0x7"]);
        assert!(windows_to_rehome("0xdead", &before, &after).is_empty());
    }

    #[test]
    fn sparse_trees_get_a_hint_rich_ones_do_not() {
        let h = sparse_tree_hint(1, 22, true, false, None).unwrap();
        assert!(
            h.contains("--force-renderer-accessibility") && h.contains("visible workspace"),
            "{h}"
        );
        assert!(
            sparse_tree_hint(0, 0, false, true, Some("kitty"))
                .unwrap()
                .contains("no accessibility tree matched")
        );
        assert!(
            sparse_tree_hint(0, 0, false, true, Some("firefox"))
                .unwrap()
                .contains("GNOME_ACCESSIBILITY=1")
        );
        assert!(sparse_tree_hint(3, 22, true, false, None).is_none());
        assert!(sparse_tree_hint(1, 80, true, false, None).is_none());
    }

    #[tokio::test]
    async fn pointer_false_waits_for_the_app_after_acting() {
        let (daemon, dir) = bg_daemon("bg-settle", Box::new(DummyBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;
        let press = |settle: Option<u64>| {
            let mut a = json!({ "element_id": "e4", "pointer": false, "observe": "none" });
            if let Some(ms) = settle {
                a["action_settle_ms"] = json!(ms);
            }
            a
        };
        let t = Instant::now();
        let r = call_session(&mut sess, "desktop_press", press(None)).await;
        assert!(r["isError"].is_null(), "{}", text_of(&r));
        assert!(t.elapsed() >= Duration::from_millis(DEFAULT_BACKGROUND_SETTLE_MS - 20));
        let t = Instant::now();
        let r = call_session(&mut sess, "desktop_press", press(Some(0))).await;
        assert!(r["isError"].is_null(), "{}", text_of(&r));
        assert!(t.elapsed() < Duration::from_millis(DEFAULT_BACKGROUND_SETTLE_MS - 100));
        assert_eq!(
            background_settle_ms(&json!({ "action_settle_ms": 99_999 })),
            5000
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn name_targets_search_the_snapshot_window_unless_pointer_true() {
        let backend = WsBackend(vec![
            win("0x1", "firefox", "3", true),
            win("0x9", "calc", "9", false),
        ]);
        let mut srv =
            McpServer::with_state_dir(Box::new(backend), false, temp_state_dir("bg-target"));
        srv.daemon.set_fake_walks(vec![dialog_map(), dialog_map()]);
        srv.session.window_key = Some("0x9".into());
        let target = json!({ "name": "Save As", "role": "btn" });
        // Background input: the session's snapshot window.
        srv.session
            .resolve_args_targets(
                "desktop_press",
                &json!({ "target": target, "pointer": false }),
            )
            .await
            .unwrap()
            .expect("target resolved");
        assert_eq!(srv.session.last_window_arg.as_deref(), Some("0x9"));
        // Auto (no `pointer`) acts on the snapshot window too.
        srv.session.window_key = Some("0x9".into());
        srv.daemon.set_fake_walks(vec![dialog_map()]);
        srv.session
            .resolve_args_targets("desktop_press", &json!({ "target": target }))
            .await
            .unwrap()
            .expect("target resolved");
        assert_eq!(srv.session.last_window_arg.as_deref(), Some("0x9"));
        // Explicit real input searches the focused window (where the input goes).
        srv.daemon.set_fake_walks(vec![dialog_map()]);
        srv.session
            .resolve_args_targets(
                "desktop_press",
                &json!({ "target": target, "pointer": true }),
            )
            .await
            .unwrap()
            .expect("target resolved");
        assert_eq!(srv.session.last_window_arg, None);
        // A snapshot window that was closed is not searched: the focused window is.
        srv.session.window_key = Some("0xgone".into());
        srv.daemon.set_fake_walks(vec![dialog_map()]);
        srv.session
            .resolve_args_targets("desktop_press", &json!({ "target": target }))
            .await
            .unwrap()
            .expect("target resolved");
        assert_eq!(srv.session.last_window_arg, None);
    }

    #[tokio::test]
    async fn pointer_false_is_refused_by_stop_lock_and_read_only() {
        use crate::session_lock::{LOCKED_MESSAGE, LockState, StaticLockProbe};
        let calls = [
            (
                "desktop_press",
                json!({ "element_id": "e4", "pointer": false }),
            ),
            (
                "desktop_focus",
                json!({ "element_id": "e2", "pointer": false }),
            ),
            (
                "desktop_type",
                json!({ "element_id": "e2", "pointer": false, "text": "x" }),
            ),
        ];
        // Panic stop.
        let (daemon, dir) = bg_daemon("bg-stop", Box::new(DummyBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;
        activity::engage_stop(&dir).unwrap();
        for (tool, args) in &calls {
            let r = call_session(&mut sess, tool, args.clone()).await;
            assert_eq!(r["isError"], true);
            assert!(text_of(&r).contains("panic stop is active"), "{tool}");
        }
        // Session lock.
        let (daemon, dir2) = bg_daemon("bg-lock", Box::new(DummyBackend), false);
        daemon.set_lock_guard(SessionLockGuard::with_probe(
            Arc::new(StaticLockProbe(LockState::Locked)),
            Duration::ZERO,
        ));
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;
        for (tool, args) in &calls {
            let r = call_session(&mut sess, tool, args.clone()).await;
            assert!(text_of(&r).contains(LOCKED_MESSAGE), "{tool}");
        }
        assert!(daemon.fake_atspi_log().is_empty());
        // --read-only.
        let (daemon, dir3) = bg_daemon("bg-ro", Box::new(DummyBackend), true);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;
        for (tool, args) in &calls {
            let r = call_session(&mut sess, tool, args.clone()).await;
            assert!(text_of(&r).contains("Read-only mode"), "{tool}");
        }
        assert!(daemon.fake_atspi_log().is_empty());
        for d in [dir, dir2, dir3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn pointer_false_workspace_guard_checks_the_target_window_not_the_focus() {
        let (daemon, dir) = bg_daemon("bg-ws", Box::new(TwoWsBackend), false);
        daemon.set_allowed_workspaces(vec!["9".into()]);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");

        // Element lives in 0x1 (workspace 9, allowed) while the focused window is on workspace 1.
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x1" })).await;
        let ok = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
        )
        .await;
        assert!(ok["isError"].is_null(), "{}", text_of(&ok));
        // Auto (no `pointer`) acts in the background too.
        let auto = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "observe": "none" }),
        )
        .await;
        assert!(auto["isError"].is_null(), "{}", text_of(&auto));
        assert!(
            text_of(&auto).contains("(background)"),
            "{}",
            text_of(&auto)
        );
        // The same call with the pointer is still judged by the focused window.
        let blocked = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": true, "observe": "none" }),
        )
        .await;
        assert_eq!(blocked["isError"], true);
        assert!(
            text_of(&blocked).starts_with("Input blocked: "),
            "{}",
            text_of(&blocked)
        );

        // Element lives in 0x2 (workspace 1, not allowed) even though that window has focus.
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x2" })).await;
        for (tool, args) in [
            (
                "desktop_press",
                json!({ "element_id": "e4", "pointer": false }),
            ),
            (
                "desktop_focus",
                json!({ "element_id": "e2", "pointer": false }),
            ),
            (
                "desktop_type",
                json!({ "element_id": "e2", "pointer": false, "text": "x" }),
            ),
        ] {
            let mut a = args.clone();
            a["observe"] = json!("none");
            let r = call_session(&mut sess, tool, a).await;
            assert_eq!(r["isError"], true, "{tool}");
            let t = text_of(&r);
            assert!(
                t.starts_with("Input blocked: ") && t.contains("allowed:"),
                "{t}"
            );
        }
        assert_eq!(
            daemon.fake_atspi_log(),
            vec!["action:/go:0:click", "action:/go:0:click"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Like [`TwoWsBackend`], but reports that only workspace 1 is on screen.
    struct HiddenWsBackend;

    #[async_trait]
    impl CompositorBackend for HiddenWsBackend {
        fn name(&self) -> &'static str {
            "hidden-ws"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            TwoWsBackend.list_windows().await
        }
        async fn focus_window(&self, _id: &str) -> Result<()> {
            panic!("must not focus a window on a hidden workspace");
        }
        async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
        async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
            Ok(Some(vec!["1".into()]))
        }
    }

    #[test]
    fn status_words_never_show_typed_text() {
        let w = |n: &str, a: Value| status_words(n, &a);
        assert_eq!(
            w("desktop_type", json!({ "text": "hunter2" })).unwrap(),
            "Typing"
        );
        assert_eq!(
            w("desktop_hotkey", json!({ "keys": ["ctrl", "s"] })).unwrap(),
            "Pressing ctrl+s"
        );
        assert_eq!(
            w("desktop_hotkey", json!({ "keys": ["h"] })).unwrap(),
            "Pressing a key"
        );
        assert!(w("desktop_list_windows", json!({})).is_none());
    }

    #[tokio::test]
    async fn dialog_opened_by_own_input_takes_the_keys_but_an_older_window_does_not() {
        let (daemon, dir) = bg_daemon("own-dialog", Box::new(TwoWsBackend), false);
        let mut sess = ClientSession::new(daemon, "t");
        let win = |id: &str, pid: Option<i32>, ws: &str| WindowInfo {
            id: id.into(),
            class: "kate".into(),
            title: id.into(),
            workspace: ws.into(),
            rect: Rect::new(0, 0, 10, 10),
            focused: false,
            pid,
        };
        let (main, old) = (win("main", Some(5), "1"), win("old", Some(5), "1"));
        sess.remember_first_seen(&[main.clone(), old.clone()]);
        std::thread::sleep(Duration::from_millis(2));
        sess.last_input_start = Some(tokio::time::Instant::now());
        let dialog = win("dialog", Some(5), "1");
        let (other_app, elsewhere) = (win("x", Some(6), "1"), win("y", Some(5), "2"));
        sess.remember_first_seen(&[
            main.clone(),
            old.clone(),
            dialog.clone(),
            other_app.clone(),
            elsewhere.clone(),
        ]);
        assert!(sess.opened_by_last_input(&dialog, &main));
        // The user going to an older window, another app or another workspace is not a dialog.
        assert!(!sess.opened_by_last_input(&old, &main));
        assert!(!sess.opened_by_last_input(&other_app, &main));
        assert!(!sess.opened_by_last_input(&elsewhere, &main));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn done_is_refused_once_when_a_window_opened_after_the_last_input() {
        let (daemon, dir) = bg_daemon("done-dialog", Box::new(TwoWsBackend), false);
        let mut sess = ClientSession::new(daemon, "t");
        // Every window of the backend is first seen after this input.
        sess.last_input_start = Some(tokio::time::Instant::now());
        let done = json!({ "done": true });
        let n = sess.daemon.backend.list_windows().await.unwrap().len();
        let r = call_session(&mut sess, "desktop_status", done.clone()).await;
        assert_eq!(r["isError"], true);
        assert!(text_of(&r).contains("opened after your last action"));
        let mut tries = 1;
        while call_session(&mut sess, "desktop_status", done.clone()).await["isError"] == true {
            tries += 1;
            assert!(tries <= n, "a window is reported more than once");
        }
        // Windows that were there before the input never stand in the way.
        sess.reported_windows.clear();
        sess.last_input_start = Some(tokio::time::Instant::now());
        let r = call_session(&mut sess, "desktop_status", done).await;
        assert!(r["isError"].is_null(), "{}", text_of(&r));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn screenshots_wait_out_closing_animations_and_old_status_is_mentioned() {
        let (daemon, dir) = bg_daemon("shot-settle", Box::new(TwoWsBackend), false);
        daemon.set_vision_only(true);
        let mut sess = ClientSession::new(daemon, "t");
        let shot = json!({ "window_id": "0x2" });
        let t = std::time::Instant::now();
        let _ = call_session(&mut sess, "desktop_snapshot", shot.clone()).await;
        assert!(t.elapsed() < SCREENSHOT_SETTLE);
        sess.input_at = Some(tokio::time::Instant::now());
        let t = std::time::Instant::now();
        let _ = call_session(&mut sess, "desktop_snapshot", shot).await;
        assert!(t.elapsed() >= SCREENSHOT_SETTLE - Duration::from_millis(20));
        // The reminder comes with an input action, once per period.
        let focus = json!({ "window_id": "0x1", "observe": "none" });
        let r = call_session(&mut sess, "desktop_focus", focus.clone()).await;
        assert!(!text_of(&r).contains("desktop_status"), "{}", text_of(&r));
        sess.status_at = tokio::time::Instant::now().checked_sub(STATUS_REMIND_AFTER * 2);
        let r = call_session(&mut sess, "desktop_focus", focus.clone()).await;
        assert!(text_of(&r).contains("desktop_status"), "{}", text_of(&r));
        let r = call_session(&mut sess, "desktop_focus", focus).await;
        assert!(!text_of(&r).contains("desktop_status"), "{}", text_of(&r));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn status_tool_needs_a_note_and_works_read_only() {
        let (daemon, dir) = bg_daemon("status-tool", Box::new(TwoWsBackend), true);
        let mut sess = ClientSession::new(daemon, "t");
        let r = call_session(&mut sess, "desktop_status", json!({})).await;
        assert_eq!(r["isError"], true);
        let r = call_session(&mut sess, "desktop_status", json!({ "note": "Reading" })).await;
        assert!(r["isError"].is_null(), "{}", text_of(&r));
        let r = call_session(&mut sess, "desktop_status", json!({ "done": true })).await;
        assert!(text_of(&r).starts_with("Finished"), "{}", text_of(&r));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_mode_falls_back_only_on_a_visible_workspace() {
        let (daemon, dir) = bg_daemon("auto-hidden", Box::new(HiddenWsBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x1" })).await;
        // `Go` has a working action: done in the background, reported as such.
        let ok = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "observe": "none" }),
        )
        .await;
        assert!(text_of(&ok).contains("(background)"), "{}", text_of(&ok));
        // `NoActions` would need a real click, but its window is on hidden workspace 9.
        let r = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e1", "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        let t = text_of(&r);
        assert!(
            t.contains("hidden workspace 9")
                && t.contains("No input was sent")
                && t.contains("desktop_request_screen"),
            "{t}"
        );
        // A named action is never replaced by a click.
        let r = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "action": "bogus", "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(!text_of(&r).contains("Clicked"), "{}", text_of(&r));
        // Background typing works without focus; a password field needs real keys.
        let typed = call_session(
            &mut sess,
            "desktop_type",
            json!({ "element_id": "e2", "text": "hi", "observe": "none" }),
        )
        .await;
        assert!(typed["isError"].is_null(), "{}", text_of(&typed));
        let pw = call_session(
            &mut sess,
            "desktop_type",
            json!({ "element_id": "e3", "text": "hi", "observe": "none" }),
        )
        .await;
        assert!(
            text_of(&pw).contains("hidden workspace 9"),
            "{}",
            text_of(&pw)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unseen_element_ids_are_refused() {
        let (daemon, dir) = bg_daemon("unseen", Box::new(TwoWsBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x1" })).await;
        assert!(sess.shown_ids.contains("e4"));
        sess.shown_ids.remove("e4");
        let r = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(text_of(&r).contains("never shown"), "{}", text_of(&r));
        assert!(daemon.fake_atspi_log().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_in_front_after_its_window_closed() {
        let (daemon, dir) = bg_daemon("in-front", Box::new(TwoWsBackend), false);
        let mut sess = ClientSession::new(daemon, "t");
        let base = TwoWsBackend.list_windows().await.unwrap().remove(0);
        let win = |id: &str, pid: i32, ws: &str, focused: bool| WindowInfo {
            id: id.into(),
            pid: Some(pid),
            workspace: ws.into(),
            focused,
            ..base.clone()
        };
        let (main, dialog) = (win("0xa", 7, "9", true), win("0xd", 8, "9", true));
        let user = |focused| win("0xu", 1, "1", focused);
        let nine = ["9".to_string()];
        // No input yet: nothing in front is the agent's.
        assert!(!sess.agent_in_front(std::slice::from_ref(&main), None));
        for w in [&main, &dialog] {
            sess.key_window = Some(w.id.clone());
            sess.remember_agent_window(std::iter::once(w));
        }
        // The dialog (another process, like GIMP's exporter) closed: focus fell to the main window.
        assert!(sess.agent_in_front(&[main.clone(), user(false)], None));
        // A window of the same app the agent never touched, on its workspace only.
        assert!(sess.agent_in_front(&[win("0xb", 7, "9", true)], None));
        assert!(!sess.agent_in_front(&[win("0xb", 7, "1", true)], None));
        // The app quit: an empty workspace is on screen, or the user went elsewhere.
        assert!(sess.agent_in_front(&[user(false)], Some(&nine)));
        assert!(!sess.agent_in_front(&[user(false)], Some(&["3".to_string()])));
        assert!(!sess.agent_in_front(&[user(false)], None));
        // The user moved on, with the dialog closed or still open.
        assert!(!sess.agent_in_front(&[win("0xa", 7, "9", false), user(true)], None));
        assert!(!sess.agent_in_front(&[win("0xd", 8, "9", false), user(true)], None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn keys_are_refused_when_focus_moved_away() {
        let (daemon, dir) = bg_daemon("keyfocus", Box::new(TwoWsBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        // The session last focused 0x1, but 0x2 has focus now.
        sess.key_window = Some("0x1".into());
        for (tool, args) in [
            (
                "desktop_hotkey",
                json!({ "keys": ["ctrl", "w"], "observe": "none" }),
            ),
            ("desktop_type", json!({ "text": "x", "observe": "none" })),
        ] {
            let r = call_session(&mut sess, tool, args).await;
            assert_eq!(r["isError"], true, "{tool}");
            assert!(
                text_of(&r).contains("Keyboard focus moved to `other-app`"),
                "{}",
                text_of(&r)
            );
        }
        // The window is gone: refused once, then the focused window is accepted.
        sess.key_window = Some("0xgone".into());
        let r = call_session(
            &mut sess,
            "desktop_hotkey",
            json!({ "keys": ["ctrl", "w"], "observe": "none" }),
        )
        .await;
        assert!(text_of(&r).contains("is gone"), "{}", text_of(&r));
        assert!(sess.key_window.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn vision_only_refuses_element_targets_and_lists_no_tree() {
        let (daemon, dir) = bg_daemon("vision", Box::new(TwoWsBackend), false);
        daemon.set_vision_only(true);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let snap = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x2" })).await;
        let t = text_of(&snap);
        assert!(t.contains("vision-only mode") && !t.contains("e1 "), "{t}");
        assert!(!t.contains("AT-SPI2:"), "{t}");
        for (tool, args) in [
            ("desktop_press", json!({ "element_id": "e1" })),
            ("desktop_press", json!({ "target": { "name": "Go" } })),
            (
                "desktop_batch",
                json!({ "actions": [{ "tool": "desktop_type", "args": { "element_id": "e2", "text": "x" } }] }),
            ),
        ] {
            let r = call_session(&mut sess, tool, args).await;
            assert_eq!(r["isError"], true, "{tool}");
            assert!(text_of(&r).contains("vision-only mode"), "{}", text_of(&r));
        }
        assert!(daemon.fake_atspi_log().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn offscreen_elements_are_never_clicked() {
        let (daemon, dir) = bg_daemon("offscreen", Box::new(TwoWsBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x2" })).await;
        // `NoActions` (e1) lies outside the visible part of its page.
        let mut els: Vec<UiElement> = sess.elements.elements().to_vec();
        els[0].offscreen = true;
        sess.elements = ElementMap::from_elements(els);
        let r = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e1", "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(
            text_of(&r).contains("outside the visible part"),
            "{}",
            text_of(&r)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn element_ids_are_found_in_text() {
        let ids: Vec<&str> = element_ids_in("[e12] button \"OK\" e3, see e45x the1 e7.").collect();
        assert_eq!(ids, vec!["e12", "e3", "e7"]);
    }

    #[test]
    fn target_window_guard_decisions() {
        let allowed = vec!["9".to_string()];
        let wins = vec![win("0x1", "a", "9", false), win("0x2", "b", "1", true)];
        assert!(target_window_block_reason(&[], &wins, Some("0x2")).is_none());
        assert!(target_window_block_reason(&allowed, &wins, Some("0x1")).is_none());
        assert!(target_window_block_reason(&allowed, &wins, Some("0x2")).is_some());
        assert!(target_window_block_reason(&allowed, &wins, Some("gone")).is_some());
        // No owning window known ("all" snapshot): refused even when the point lies inside an
        // allowed window, since another workspace's window can occupy the same coordinates.
        assert!(target_window_block_reason(&allowed, &wins, Some("all")).is_some());
        assert!(
            target_window_block_reason(&allowed, &wins, None)
                .unwrap()
                .contains("allowed: 9")
        );
        assert!(target_window_block_reason(&[], &wins, Some("all")).is_none());
    }

    // ---- desktop_cursor ----

    struct CursorBackend(std::sync::Mutex<(i32, i32)>);

    #[async_trait]
    impl CompositorBackend for CursorBackend {
        fn name(&self) -> &'static str {
            "cursor"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(vec![])
        }
        async fn focus_window(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
        async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
            Ok(Some(*self.0.lock().unwrap()))
        }
    }

    #[test]
    fn cursor_report_shape_and_user_moved_logic() {
        let r = cursor_report(Some((812, 440)), Some((640, 360)));
        assert_eq!(
            r,
            json!({"supported": true, "x": 812, "y": 440, "last_agent_x": 640, "last_agent_y": 360, "user_moved": true})
        );
        // Within a few pixels: not moved.
        assert_eq!(
            cursor_report(Some((642, 361)), Some((640, 360)))["user_moved"],
            false
        );
        assert_eq!(
            cursor_report(Some((640, 360)), Some((640, 360)))["user_moved"],
            false
        );
        assert_eq!(
            cursor_report(Some((650, 360)), Some((640, 360)))["user_moved"],
            true
        );
        // The agent never moved the pointer: false, with null last_agent_*.
        let never = cursor_report(Some((5, 6)), None);
        assert_eq!(never["user_moved"], false);
        assert!(never["last_agent_x"].is_null() && never["last_agent_y"].is_null());
        // Unsupported backend: every coordinate is null.
        assert_eq!(
            cursor_report(None, Some((1, 2))),
            json!({"supported": false, "x": null, "y": null, "last_agent_x": null, "last_agent_y": null, "user_moved": false})
        );
    }

    #[tokio::test]
    async fn desktop_cursor_reports_position_is_read_only_and_updates_capability() {
        let dir = temp_state_dir("cursor");
        let backend = CursorBackend(std::sync::Mutex::new((100, 100)));
        // read_only + panic stop: still allowed.
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), true, dir.clone());
        activity::engage_stop(&dir).unwrap();
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let r = call_session(&mut sess, "desktop_cursor", json!({})).await;
        assert!(r["isError"].is_null(), "{r}");
        let v: Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["supported"], true);
        assert_eq!((v["x"].as_i64(), v["y"].as_i64()), (Some(100), Some(100)));
        assert!(v["last_agent_x"].is_null());
        assert_eq!(v["user_moved"], false);

        daemon.set_last_agent_pointer(100, 100);
        let r = call_session(&mut sess, "desktop_cursor", json!({})).await;
        let v: Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["last_agent_x"], 100);
        assert_eq!(v["user_moved"], false);
        daemon.set_last_agent_pointer(10, 10);
        let r = call_session(&mut sess, "desktop_cursor", json!({})).await;
        let v: Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["user_moved"], true);

        let init = sess
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
            .await
            .unwrap();
        assert_eq!(
            init["result"]["capabilities"]["desktop"]["cursorQuery"],
            true
        );

        // A backend without a cursor query reports supported:false and cursorQuery:false.
        let mut plain = ClientSession::new(
            SharedDaemon::with_state_dir(Box::new(DummyBackend), false, dir.clone()),
            "t",
        );
        let r = call_session(&mut plain, "desktop_cursor", json!({})).await;
        let v: Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["supported"], false);
        assert!(v["x"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn workspace_guard_blocks_focus_window_id_with_pointer_false() {
        let windows = vec![
            win("0xa", "kitty", "1", true),
            win("0xb", "calc", "9", false),
        ];
        let mut srv = McpServer::with_backend(Box::new(WsBackend(windows)), false);
        srv.set_allowed_workspaces(vec!["9".into()]);

        // Regression test for bypass: `desktop_focus` with `window_id` + `pointer:false` must
        // still enforce `focus_block_reason` and never switch focus to a disallowed workspace.
        let r = call(
            &mut srv,
            "desktop_focus",
            json!({ "window_id": "0xa", "pointer": false, "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true, "{r}");
        let t = text_of(&r);
        assert!(
            t.starts_with("Input blocked: ") && t.contains("allowed: 9"),
            "{t}"
        );

        // Focusing an allowed window still works even if `pointer:false` is passed.
        let ok = call(
            &mut srv,
            "desktop_focus",
            json!({ "window_id": "0xb", "pointer": false, "observe": "none" }),
        )
        .await;
        assert!(ok.get("isError").is_none(), "{ok}");
    }

    #[tokio::test]
    async fn workspace_guard_blocks_pointer_true_press_on_disallowed_target_window() {
        // Allowed window (ws 9) is focused and covers the same screen rect as disallowed ws 1.
        let backend = WsBackend(vec![
            win("0x9", "calc", "9", true),
            win("0x1", "kitty", "1", false),
        ]);
        let (daemon, dir) = bg_daemon("bg-bypass1", Box::new(backend), false);
        daemon.set_allowed_workspaces(vec!["9".into()]);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");

        // 1. Read-only snapshot of disallowed window 0x1, then default `pointer:true` press by id.
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x1" })).await;
        let blocked = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "observe": "none" }),
        )
        .await;
        assert_eq!(blocked["isError"], true, "{blocked}");
        let t = text_of(&blocked);
        assert!(
            t.starts_with("Input blocked: ") && t.contains("allowed: 9"),
            "{t}"
        );

        // 2. Single-shot `desktop_press` with `target: { window: "0x1" }` (default pointer:true).
        let blocked2 = call_session(
            &mut sess,
            "desktop_press",
            json!({
                "target": { "name": "Go", "role": "btn", "window": "0x1" },
                "observe": "none"
            }),
        )
        .await;
        assert_eq!(blocked2["isError"], true, "{blocked2}");
        let t2 = text_of(&blocked2);
        assert!(
            t2.starts_with("Input blocked: ") && t2.contains("allowed: 9"),
            "{t2}"
        );

        // 3. Elements from an "all" snapshot must also be refused when --allow-workspace is set.
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "all" })).await;
        let blocked3 = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "observe": "none" }),
        )
        .await;
        assert_eq!(blocked3["isError"], true, "{blocked3}");
        assert!(
            text_of(&blocked3).starts_with("Input blocked: "),
            "{}",
            text_of(&blocked3)
        );

        // Zero AT-SPI actions were ever sent to the disallowed window.
        assert!(
            daemon.fake_atspi_log().is_empty(),
            "{:?}",
            daemon.fake_atspi_log()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn blocked_batch_and_background_calls_never_flash_controlling_and_bg_labels_target() {
        // 1. Blocked desktop_batch under --read-only must never write State::Controlling.
        let (daemon_ro, dir_ro) = bg_daemon("ro-flash", Box::new(TwoWsBackend), true);
        daemon_ro.enable_activity(false);
        let mut s_ro = ClientSession::new(Arc::clone(&daemon_ro), "ro-client");
        let _ = call_session(&mut s_ro, "desktop_snapshot", json!({ "window_id": "0x1" })).await;
        let r = call_session(
            &mut s_ro,
            "desktop_batch",
            json!({
                "observe": "none",
                "actions": [{ "tool": "desktop_press", "args": { "element_id": "e4", "pointer": false } }]
            }),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert_ne!(
            activity::aggregate(&dir_ro).state,
            activity::State::Controlling
        );
        daemon_ro.shutdown();

        // 2. Blocked pointer:false call under --allow-workspace must never write State::Controlling;
        //    allowed pointer:false call must attribute the target window class ("calc"), not focus ("firefox").
        let backend = WsBackend(vec![
            win("0x1", "calc", "9", false),
            win("0x2", "firefox", "1", true),
        ]);
        let (daemon_ws, dir_ws) = bg_daemon("ws-flash", Box::new(backend), false);
        daemon_ws.set_allowed_workspaces(vec!["9".into()]);
        daemon_ws.enable_activity(false);
        let mut s_ws = ClientSession::new(Arc::clone(&daemon_ws), "bg-client");

        // Snapshot disallowed 0x2, try pointer:false -> blocked without Controlling flash.
        let _ = call_session(&mut s_ws, "desktop_snapshot", json!({ "window_id": "0x2" })).await;
        let blocked = call_session(
            &mut s_ws,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
        )
        .await;
        assert_eq!(blocked["isError"], true);
        assert_ne!(
            activity::aggregate(&dir_ws).state,
            activity::State::Controlling
        );

        // Snapshot allowed 0x1 ("calc") while "firefox" is focused -> Controlling target is "calc".
        let _ = call_session(&mut s_ws, "desktop_snapshot", json!({ "window_id": "0x1" })).await;
        let ok = call_session(
            &mut s_ws,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "action_settle_ms": 0, "observe": "none" }),
        )
        .await;
        assert!(ok["isError"].is_null(), "{}", text_of(&ok));
        // Background input publishes background work (a badge, never the orange border).
        let agg = activity::aggregate(&dir_ws);
        assert_ne!(agg.state, activity::State::Controlling);
        assert_ne!(agg.state, activity::State::Idle);
        assert_eq!(agg.target, "calc");
        assert_eq!(agg.client, "bg-client");
        daemon_ws.shutdown();

        for d in [dir_ro, dir_ws] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn background_observe_expect_and_pinned_get_text_stay_on_background_window() {
        let backend = WsBackend(vec![
            win("0x9", "calc", "9", false),
            win("0x1", "kitty", "1", true),
        ]);
        let (daemon, dir) = bg_daemon("bg-stay", Box::new(backend), false);
        daemon.set_allowed_workspaces(vec!["9".into()]);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");

        // 1. Snapshot without `window_id` when 0x9 was focused (simulated by setting window_key
        //    directly with last_window_arg=None), then user switches focus to 0x1.
        //    A `pointer:false` press with `observe:"diff"` must observe 0x9, NOT jump to 0x1.
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x9" })).await;
        sess.last_window_arg = None;
        let r = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "action_settle_ms": 0, "settle_ms": 0, "observe": "diff" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{}", text_of(&r));
        assert!(text_of(&r).contains("[calc]"), "{}", text_of(&r));
        assert_eq!(sess.window_key.as_deref(), Some("0x9"));

        // 2. Pinned snapshot (`window_id: "0x9"`) + `desktop_get_text` with unqualified `target`
        //    stays on `0x9` instead of jumping to focused `0x1`.
        let _ = call_session(&mut sess, "desktop_snapshot", json!({ "window_id": "0x9" })).await;
        let _ = sess
            .resolve_args_targets(
                "desktop_get_text",
                &json!({ "target": { "name": "Go", "role": "btn" } }),
            )
            .await
            .unwrap()
            .expect("target resolved");
        assert_eq!(sess.window_key.as_deref(), Some("0x9"));
        assert_eq!(sess.last_window_arg.as_deref(), Some("0x9"));

        // 3. `desktop_batch` with `pointer:false` + unqualified `expect.target` stays on `0x9`.
        let b = call_session(
            &mut sess,
            "desktop_batch",
            json!({
                "observe": "diff",
                "settle_ms": 0,
                "actions": [{
                    "tool": "desktop_press",
                    "args": { "target": { "name": "Go", "role": "btn" }, "pointer": false, "action_settle_ms": 0 },
                    "expect": { "target": { "name": "Go", "role": "btn" }, "state": "appears", "timeout_ms": 200 }
                }]
            }),
        )
        .await;
        assert!(b["isError"].is_null(), "{}", text_of(&b));
        assert!(text_of(&b).contains("[calc]"), "{}", text_of(&b));
        assert_eq!(sess.window_key.as_deref(), Some("0x9"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pointer_false_observe_does_not_stack_settle_ms_on_action_settle_ms() {
        let (daemon, dir) = bg_daemon("bg-nostack", Box::new(DummyBackend), false);
        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;
        let t = Instant::now();
        // action_settle_ms=120 already covers settle_ms=150 (only 30ms left, not 270ms).
        let r = call_session(
            &mut sess,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "action_settle_ms": 120, "settle_ms": 150, "observe": "diff" }),
        )
        .await;
        assert!(r["isError"].is_null(), "{}", text_of(&r));
        let elapsed = t.elapsed();
        assert!(
            elapsed < Duration::from_millis(240),
            "expected action_settle_ms + observe settle_ms not to stack; took {elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn learned_profile_requires_3_silent_runs_uses_short_event_cap_and_resets_on_reaction() {
        let (daemon1, dir) = bg_daemon("profile-silent", Box::new(DummyBackend), false);
        let mut sess1 = ClientSession::new(Arc::clone(&daemon1), "t1");
        let _ = call_session(&mut sess1, "desktop_snapshot", json!({})).await;

        // Runs 1..=3: each silent action waits the full 1500 ms until 3 consecutive silent actions
        // are observed.
        let mut _keep_alive = Vec::new();
        for run in 1..=profiles::SILENT_STREAK_THRESHOLD {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            _keep_alive.push(tx);
            daemon1.push_fake_bg_event_rx(rx);
            let t = tokio::time::Instant::now();
            let r = call_session(
                &mut sess1,
                "desktop_press",
                json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
            )
            .await;
            let d = t.elapsed();
            assert!(r["isError"].is_null(), "{}", text_of(&r));
            assert!(
                d >= a11y_events::MAX_WAIT,
                "run {run} should wait full 1500 ms event timeout, got {d:?}"
            );
            assert!(
                text_of(&r).contains("the app sent no accessibility events"),
                "run {run} missing no-events note: {}",
                text_of(&r)
            );
            if run < profiles::SILENT_STREAK_THRESHOLD {
                assert!(
                    !daemon1.profiles.sends_no_atspi_events("test"),
                    "must not mark silent after only {run} silent run(s)"
                );
            }
        }
        assert!(dir.join("profiles.json").exists());
        assert!(daemon1.profiles.sends_no_atspi_events("test"));

        // Run 4 on a freshly instantiated daemon reading the persisted profiles.json:
        // still subscribes to events, uses the 120 ms short cap, and keeps the no-events note!
        let daemon2 = SharedDaemon::with_state_dir(Box::new(DummyBackend), false, dir.clone());
        let map = ElementMap::from_elements(vec![
            mk("push button", "NoActions", "/plain"),
            mk("entry", "Name", "/entry"),
            mk("password text", "Secret", "/pw"),
            mk("push button", "Go", "/go"),
        ]);
        daemon2.set_fake_walks(vec![map]);
        let mut fake = FakeAtspi::default();
        fake.nodes.insert(
            "/go".into(),
            FakeAtspiNode {
                actions: vec!["click".into()],
                action_succeeds: true,
                ..Default::default()
            },
        );
        daemon2.set_fake_atspi(fake);

        let (_tx4, rx4) = tokio::sync::mpsc::channel(4);
        daemon2.push_fake_bg_event_rx(rx4);
        let mut sess2 = ClientSession::new(Arc::clone(&daemon2), "t2");
        let _ = call_session(&mut sess2, "desktop_snapshot", json!({})).await;
        let t4 = tokio::time::Instant::now();
        let r4 = call_session(
            &mut sess2,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
        )
        .await;
        let d4 = t4.elapsed();
        assert!(r4["isError"].is_null(), "{}", text_of(&r4));
        assert_eq!(
            d4,
            Duration::from_millis(profiles::SHORT_SILENT_SETTLE_MS),
            "4th run should use short 120 ms event cap"
        );
        assert!(
            text_of(&r4).contains("the app sent no accessibility events within 120 ms"),
            "short wait must still report no-events note, got: {}",
            text_of(&r4)
        );

        // Run 5: app reacts during the short subscribed wait -> resets silent streak to 0!
        let (tx5, rx5) = tokio::sync::mpsc::channel(4);
        daemon2.push_fake_bg_event_rx(rx5);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx5.send(()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let r5 = call_session(
            &mut sess2,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
        )
        .await;
        assert!(r5["isError"].is_null(), "{}", text_of(&r5));
        assert!(
            !text_of(&r5).contains("the app sent no accessibility events"),
            "reacting app should not get no-events note"
        );
        assert!(
            !daemon2.profiles.sends_no_atspi_events("test"),
            "reaction must reset silent_event_streak"
        );

        // Run 6 (silent again): back to full 1500 ms wait since streak was reset!
        let (_tx6, rx6) = tokio::sync::mpsc::channel(4);
        daemon2.push_fake_bg_event_rx(rx6);
        let t6 = tokio::time::Instant::now();
        let r6 = call_session(
            &mut sess2,
            "desktop_press",
            json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
        )
        .await;
        assert!(r6["isError"].is_null(), "{}", text_of(&r6));
        assert!(
            t6.elapsed() >= a11y_events::MAX_WAIT,
            "after streak reset, silent run must wait full 1500 ms again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn no_profiles_switch_disables_learning_and_keeps_full_wait() {
        let (daemon, dir) = bg_daemon("profile-off", Box::new(DummyBackend), false);
        daemon.set_profiles_enabled(false);

        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(&mut sess, "desktop_snapshot", json!({})).await;

        let mut _keep = Vec::new();
        for run in 1..=4 {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            _keep.push(tx);
            daemon.push_fake_bg_event_rx(rx);
            let t = tokio::time::Instant::now();
            let r = call_session(
                &mut sess,
                "desktop_press",
                json!({ "element_id": "e4", "pointer": false, "observe": "none" }),
            )
            .await;
            assert!(r["isError"].is_null(), "{}", text_of(&r));
            assert!(
                t.elapsed() >= a11y_events::MAX_WAIT,
                "run {run} with --no-profiles should still wait full event timeout"
            );
        }
        assert!(!dir.join("profiles.json").exists());
        assert!(!dir.join("profiles.salt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn learned_qt5_dropdown_profile_suggests_desktop_request_screen_straight_away() {
        struct HiddenQtBackend;
        #[async_trait]
        impl CompositorBackend for HiddenQtBackend {
            fn name(&self) -> &'static str {
                "hidden-qt"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                Ok(vec![
                    WindowInfo {
                        id: "0x1".into(),
                        class: "kitty".into(),
                        title: "User".into(),
                        workspace: "1".into(),
                        rect: Rect::new(0, 0, 800, 600),
                        focused: true,
                        pid: Some(10),
                    },
                    WindowInfo {
                        id: "0xqt".into(),
                        class: "qt5_app.py".into(),
                        title: "Signup".into(),
                        workspace: "9".into(),
                        rect: Rect::new(0, 0, 800, 600),
                        focused: false,
                        pid: Some(20),
                    },
                ])
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                Ok(())
            }
            async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
                Ok(RgbImage::new(16, 16))
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, 1920, 1080))
            }
            async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
                Ok(Some(vec!["1".into()]))
            }
        }

        let dir = temp_state_dir("profile-qt5-dd");
        let daemon = SharedDaemon::with_state_dir(Box::new(HiddenQtBackend), false, dir.clone());
        daemon
            .profiles
            .record_dropdown_needs_real_input("qt5_app.py", true);
        daemon.set_fake_walks(vec![ElementMap::from_elements(vec![mk(
            "combo box",
            "Plan",
            "/combo",
        )])]);
        let mut fake = FakeAtspi::default();
        fake.nodes.insert("/combo".into(), FakeAtspiNode::default());
        daemon.set_fake_atspi(fake);

        let mut sess = ClientSession::new(Arc::clone(&daemon), "t");
        let _ = call_session(
            &mut sess,
            "desktop_snapshot",
            json!({ "window_id": "0xqt" }),
        )
        .await;

        // Auto mode on a hidden workspace immediately refuses and suggests desktop_request_screen.
        let r = call_session(
            &mut sess,
            "desktop_type",
            json!({ "element_id": "e1", "text": "Pro", "observe": "none" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        let msg = text_of(&r);
        assert!(
            msg.contains("desktop_request_screen"),
            "expected desktop_request_screen hint, got: {msg}"
        );
        assert!(
            msg.contains("learned app profile"),
            "expected learned app profile note, got: {msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
