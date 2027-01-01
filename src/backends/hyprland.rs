use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use image::RgbImage;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::backends::{CompositorBackend, WindowEvent, WindowEventKind};
use crate::input::uinput::{CompositorBinding, MOD_MASK, parse_hyprland_key_name};
use crate::types::{Rect, WindowInfo};

const IPC_TIMEOUT: Duration = Duration::from_secs(3);
const GRIM_TIMEOUT: Duration = Duration::from_secs(5);

#[allow(dead_code)]
enum SocketError {
    Connect(anyhow::Error),
    Io(anyhow::Error),
}

/// Hyprland compositor backend using Hyprland's UNIX IPC socket (with `hyprctl` fallback)
/// and `grim` for Wayland screen capture.
#[derive(Debug, Clone)]
pub struct HyprlandBackend {
    socket_path: Option<PathBuf>,
    event_socket_path: Option<PathBuf>,
    lua_dispatch: Arc<AtomicBool>,
}

impl HyprlandBackend {
    /// Create a Hyprland backend using `XDG_RUNTIME_DIR` and `HYPRLAND_INSTANCE_SIGNATURE`.
    pub fn from_env() -> Result<Self> {
        let (socket_path, event_socket_path) = match (
            env::var_os("XDG_RUNTIME_DIR"),
            env::var_os("HYPRLAND_INSTANCE_SIGNATURE"),
        ) {
            (Some(runtime_dir), Some(sig)) => (
                resolve_socket_path(Path::new(&runtime_dir), &sig),
                resolve_event_socket_path(Path::new(&runtime_dir), &sig),
            ),
            _ => (None, None),
        };

        Ok(Self {
            socket_path,
            event_socket_path,
            lua_dispatch: Arc::new(AtomicBool::new(false)),
        })
    }

    #[cfg(test)]
    fn with_socket_path(socket_path: Option<PathBuf>) -> Self {
        Self {
            socket_path,
            event_socket_path: None,
            lua_dispatch: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn with_socket_paths(socket_path: Option<PathBuf>, event_socket_path: Option<PathBuf>) -> Self {
        Self {
            socket_path,
            event_socket_path,
            lua_dispatch: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Return the resolved Hyprland IPC socket path, if available.
    pub fn socket_path(&self) -> Option<&PathBuf> {
        self.socket_path.as_ref()
    }

    /// Return the resolved Hyprland event socket (`.socket2.sock`) path, if available.
    pub fn event_socket_path(&self) -> Option<&PathBuf> {
        self.event_socket_path.as_ref()
    }

    /// Send a raw command over Hyprland's `.socket.sock` and return raw bytes.
    /// Distinguishes pre-connect failures from post-connect I/O failures so mutating
    /// dispatchers never double-execute via `hyprctl` fallback.
    async fn send_socket_command_bytes(
        &self,
        cmd: &str,
    ) -> std::result::Result<Vec<u8>, SocketError> {
        let path = self.socket_path.as_ref().ok_or_else(|| {
            SocketError::Connect(anyhow!("Hyprland IPC socket path is unavailable"))
        })?;

        let mut stream = tokio::time::timeout(IPC_TIMEOUT, UnixStream::connect(path))
            .await
            .map_err(|_| {
                SocketError::Connect(anyhow!(
                    "Timed out connecting to Hyprland socket at {}",
                    path.display()
                ))
            })?
            .with_context(|| format!("Failed to connect to Hyprland socket at {}", path.display()))
            .map_err(SocketError::Connect)?;

        let io_fut = async {
            stream
                .write_all(cmd.as_bytes())
                .await
                .context("Failed to write command to Hyprland socket")?;
            stream
                .shutdown()
                .await
                .context("Failed to half-close Hyprland socket")?;

            let mut buf = Vec::with_capacity(4096);
            stream
                .read_to_end(&mut buf)
                .await
                .context("Failed to read response from Hyprland socket")?;
            Ok::<Vec<u8>, anyhow::Error>(buf)
        };

        tokio::time::timeout(IPC_TIMEOUT, io_fut)
            .await
            .map_err(|_| {
                SocketError::Io(anyhow!(
                    "Timed out waiting for Hyprland socket response after {}s",
                    IPC_TIMEOUT.as_secs()
                ))
            })?
            .map_err(SocketError::Io)
    }

    /// Query Hyprland JSON IPC (e.g. `clients`, `monitors`, `activewindow`),
    /// preferring the direct UNIX socket and falling back to `hyprctl <cmd> -j`.
    async fn query_json_bytes(&self, command: &str) -> Result<Vec<u8>> {
        if self.socket_path.is_some() {
            let socket_cmd = format!("j/{command}");
            if let Ok(resp) = self.send_socket_command_bytes(&socket_cmd).await {
                return Ok(resp);
            }
        }

        let mut cmd = Command::new("hyprctl");
        cmd.args([command, "-j"]).kill_on_drop(true);
        let output = tokio::time::timeout(IPC_TIMEOUT, cmd.output())
            .await
            .with_context(|| format!("Timed out executing `hyprctl {command} -j`"))?
            .with_context(|| format!("Failed to execute `hyprctl {command} -j`"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "`hyprctl {command} -j` failed ({}): {}",
                output.status,
                stderr.trim()
            );
        }

        Ok(output.stdout)
    }

    /// Query the current logical cursor position `(x, y)` from Hyprland.
    /// Used for click-accuracy verification and quantization benchmarks.
    pub async fn cursor_pos(&self) -> Result<(i32, i32)> {
        let bytes = self.query_json_bytes("cursorpos").await?;
        let pos: HyprCursorPos =
            serde_json::from_slice(&bytes).context("Failed to parse Hyprland cursorpos JSON")?;
        Ok((pos.x, pos.y))
    }

    /// Pictures of the windows that our own badge or cards cover, so the agent sees the app rather
    /// than our status. Costs one more small IPC query when nothing is covered.
    async fn uncover(&self, region: Option<Rect>) -> Result<(Rect, Vec<(Uncover, RgbImage)>)> {
        let layers = self.query_json_bytes("layers").await?;
        if !String::from_utf8_lossy(&layers).contains("\"linux-desktop-mcp-") {
            return Ok((Rect::default(), Vec::new()));
        }
        let (clients, monitors) = tokio::join!(
            self.query_json_bytes("clients"),
            self.query_json_bytes("monitors")
        );
        let (clients, monitors) = (clients?, monitors?);
        let shot_rect = match region {
            Some(r) => r,
            None => parse_desktop_bounds(&monitors)?,
        };
        let mut windows = Vec::new();
        for u in plan_uncover(&layers, &clients, &monitors, region)? {
            if let Ok(picture) = run_grim(&["-T".to_string(), u.stable_id.clone()]).await {
                windows.push((u, picture));
            }
        }
        Ok((shot_rect, windows))
    }

    /// Run a Hyprland dispatcher command (e.g. `focuswindow address:0x...`),
    /// preferring the direct UNIX socket and falling back to `hyprctl dispatch ...`.
    async fn dispatch(&self, dispatcher: &str, arg: &str) -> Result<()> {
        self.dispatch_raw(&format!("{dispatcher} {arg}")).await
    }

    /// Send `dispatch <payload>`, where `payload` is either a legacy `dispatcher arg` pair
    /// or (Hyprland >= 0.57) a Lua dispatcher expression such as `hl.dsp.focus({...})`.
    async fn dispatch_raw(&self, payload: &str) -> Result<()> {
        if self.socket_path.is_some() {
            let socket_cmd = format!("dispatch {payload}");
            match self.send_socket_command_bytes(&socket_cmd).await {
                Ok(resp) => {
                    let text = String::from_utf8_lossy(&resp);
                    let trimmed = text.trim();
                    if trimmed == "ok" {
                        return Ok(());
                    }
                    bail!("Hyprland dispatch `{payload}` returned error: {trimmed}");
                }
                // Only fall back to `hyprctl` if connecting to the socket itself failed;
                // post-connect I/O failures may have already dispatched the command.
                Err(SocketError::Io(err)) => return Err(err),
                Err(SocketError::Connect(_)) => {}
            }
        }

        let mut cmd = Command::new("hyprctl");
        cmd.args(["dispatch", payload]).kill_on_drop(true);
        let output = tokio::time::timeout(IPC_TIMEOUT, cmd.output())
            .await
            .with_context(|| format!("Timed out executing `hyprctl dispatch {payload}`"))?
            .with_context(|| format!("Failed to execute `hyprctl dispatch {payload}`"))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || stdout.trim() != "ok" {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "`hyprctl dispatch {payload}` failed: stdout=`{}` stderr=`{}`",
                stdout.trim(),
                stderr.trim()
            );
        }

        Ok(())
    }
}

fn is_safe_instance_signature(sig: &str) -> bool {
    !sig.is_empty()
        && !sig.contains('/')
        && !sig.contains('\\')
        && !sig.contains("..")
        && !sig.contains('\0')
}

fn resolve_socket_path(runtime_dir: &Path, sig: &OsStr) -> Option<PathBuf> {
    let sig_str = sig.to_str()?;
    if !is_safe_instance_signature(sig_str) {
        return None;
    }
    let path = runtime_dir.join("hypr").join(sig_str).join(".socket.sock");
    if path.exists() { Some(path) } else { None }
}

fn resolve_event_socket_path(runtime_dir: &Path, sig: &OsStr) -> Option<PathBuf> {
    let sig_str = sig.to_str()?;
    if !is_safe_instance_signature(sig_str) {
        return None;
    }
    let path = runtime_dir.join("hypr").join(sig_str).join(".socket2.sock");
    if path.exists() { Some(path) } else { None }
}

fn format_grim_scale(scale_hint: Option<f64>) -> Option<String> {
    let s = scale_hint?;
    if s.is_finite() && s > 0.05 && s < 0.999 {
        Some(format!("{s:.4}"))
    } else {
        None
    }
}

/// Shared Wayland `grim` screenshot helper used by Hyprland and Sway/wlroots backends.
/// Uses uncompressed PPM (`-t ppm -`), optional compositor-side downscaling (`-s <scale>`),
/// a 5 s timeout, and zero-extra-allocation in-place PPM decoding on a blocking thread.
pub(crate) async fn capture_with_grim(
    region: Option<Rect>,
    scale_hint: Option<f64>,
) -> Result<RgbImage> {
    let mut args = Vec::new();
    if let Some(rect) = region {
        if !rect.is_non_empty() {
            bail!("Capture region must have non-zero width and height");
        }
        args.extend(["-g".to_string(), rect.to_grim_geometry()]);
    }
    if let Some(scale_arg) = format_grim_scale(scale_hint) {
        args.extend(["-s".to_string(), scale_arg]);
    }
    run_grim(&args).await
}

async fn run_grim(args: &[String]) -> Result<RgbImage> {
    let mut cmd = Command::new("grim");
    crate::screen::apply_active(&mut cmd);
    cmd.kill_on_drop(true);
    cmd.args(args).args(["-t", "ppm", "-"]);

    let output = tokio::time::timeout(GRIM_TIMEOUT, cmd.output())
        .await
        .context("Timed out waiting for `grim`")?
        .context("Failed to execute `grim` (is `grim` installed?)")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("`grim` exited with {}: {}", output.status, stderr.trim());
    }

    let stdout = output.stdout;
    tokio::task::spawn_blocking(move || decode_ppm_p6_to_rgb(stdout))
        .await
        .context("PPM decode task panicked")?
}

#[derive(Debug, Deserialize)]
struct HyprWorkspaceRef {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HyprClient {
    address: String,
    #[serde(default = "default_true")]
    mapped: bool,
    at: [i32; 2],
    size: [i32; 2],
    workspace: HyprWorkspaceRef,
    class: String,
    title: String,
    pid: Option<i32>,
    #[serde(default)]
    focus_history_id: i32,
    /// Hyprland's handle for single-window capture (`grim -T`).
    #[serde(default)]
    stable_id: Option<String>,
    #[serde(default)]
    floating: bool,
    #[serde(default)]
    fullscreen: i32,
    #[serde(default)]
    hidden: bool,
}

/// A window under one of our own badges or cards, to be painted over it in a screenshot.
#[derive(Debug, PartialEq, Eq)]
struct Uncover {
    stable_id: String,
    window: Rect,
    /// Parts of the screen to repaint.
    areas: Vec<Rect>,
}

/// Which windows lie under our on-screen status and cards, bottom to top. The border is left out:
/// it only touches the screen's outermost pixels.
fn plan_uncover(
    layers: &[u8],
    clients: &[u8],
    monitors: &[u8],
    region: Option<Rect>,
) -> Result<Vec<Uncover>> {
    let layers: serde_json::Value = serde_json::from_slice(layers)?;
    let int = |v: &serde_json::Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
    let ours: Vec<Rect> = layers
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(|o| o["levels"].as_object())
        .flat_map(|levels| levels.values())
        .filter_map(|l| l.as_array())
        .flatten()
        .filter(|l| {
            l["namespace"]
                .as_str()
                .is_some_and(|n| n.starts_with("linux-desktop-mcp-") && !n.ends_with("-overlay"))
        })
        .filter_map(|l| {
            Some(Rect::new(
                int(&l["x"])?,
                int(&l["y"])?,
                u32::try_from(int(&l["w"])?).ok()?,
                u32::try_from(int(&l["h"])?).ok()?,
            ))
        })
        .filter_map(|r| match region {
            Some(region) => intersect(r, region),
            None => Some(r),
        })
        .collect();
    if ours.is_empty() {
        return Ok(Vec::new());
    }
    let monitors: serde_json::Value = serde_json::from_slice(monitors)?;
    let visible: Vec<&str> = monitors
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| {
            [
                m["activeWorkspace"]["name"].as_str(),
                m["specialWorkspace"]["name"].as_str(),
            ]
        })
        .flatten()
        .filter(|n| !n.is_empty())
        .collect();
    let mut clients: Vec<HyprClient> = serde_json::from_slice(clients)?;
    clients.retain(|c| c.mapped && !c.hidden && visible.contains(&c.workspace.name.as_str()));
    clients.sort_by_key(|c| {
        (
            c.workspace.name.starts_with("special"),
            c.fullscreen > 0,
            c.floating,
            -c.focus_history_id,
        )
    });
    Ok(clients
        .into_iter()
        .filter_map(|c| {
            let [w, h] = c.size.map(|n| u32::try_from(n).unwrap_or(0));
            let window = Rect::new(c.at[0], c.at[1], w, h);
            let areas: Vec<Rect> = ours.iter().filter_map(|r| intersect(*r, window)).collect();
            let stable_id = c
                .stable_id
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
            (!areas.is_empty()).then_some(Uncover {
                stable_id,
                window,
                areas,
            })
        })
        .collect())
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let right = |r: Rect| i64::from(r.x) + i64::from(r.width);
    let bottom = |r: Rect| i64::from(r.y) + i64::from(r.height);
    let w = u32::try_from(right(a).min(right(b)) - i64::from(x)).ok()?;
    let h = u32::try_from(bottom(a).min(bottom(b)) - i64::from(y)).ok()?;
    (w > 0 && h > 0).then(|| Rect::new(x, y, w, h))
}

/// Copy `areas` of a window's own picture into a screenshot of `shot_rect` (logical pixels; the
/// two pictures may have different scales).
fn paint_window(shot: &mut RgbImage, shot_rect: Rect, picture: &RgbImage, u: &Uncover) {
    if !shot_rect.is_non_empty() || !u.window.is_non_empty() {
        return;
    }
    let sx = f64::from(shot.width()) / f64::from(shot_rect.width);
    let sy = f64::from(shot.height()) / f64::from(shot_rect.height);
    let px = f64::from(picture.width()) / f64::from(u.window.width);
    let py = f64::from(picture.height()) / f64::from(u.window.height);
    let span = |from: i32, len: u32, origin: i32, scale: f64, max: u32| {
        let at = |v: i32| {
            ((f64::from(v) - f64::from(origin)) * scale)
                .round()
                .max(0.0) as u32
        };
        at(from).min(max)..at(from.saturating_add_unsigned(len)).min(max)
    };
    for a in &u.areas {
        for y in span(a.y, a.height, shot_rect.y, sy, shot.height()) {
            let wy = (f64::from(y) + 0.5) / sy + f64::from(shot_rect.y - u.window.y);
            for x in span(a.x, a.width, shot_rect.x, sx, shot.width()) {
                let wx = (f64::from(x) + 0.5) / sx + f64::from(shot_rect.x - u.window.x);
                let (ix, iy) = ((wx * px).max(0.0) as u32, (wy * py).max(0.0) as u32);
                if let Some(p) = picture.get_pixel_checked(ix, iy) {
                    shot.put_pixel(x, y, *p);
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct HyprActiveWindow {
    address: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HyprCursorPos {
    x: i32,
    y: i32,
}

#[derive(Debug, Deserialize)]
struct HyprMonitor {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    #[serde(default = "default_scale")]
    scale: f64,
    #[serde(default)]
    transform: u8,
    #[serde(default)]
    disabled: bool,
}

fn default_true() -> bool {
    true
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Debug, Deserialize)]
struct HyprBind {
    #[serde(default)]
    mouse: bool,
    #[serde(default)]
    modmask: u32,
    #[serde(default)]
    submap: String,
    #[serde(default)]
    submap_universal: serde_json::Value,
    #[serde(default)]
    key: String,
    #[serde(default)]
    keycode: u32,
    #[serde(default)]
    catch_all: bool,
    #[serde(default)]
    description: String,
    #[serde(default)]
    dispatcher: String,
}

fn is_submap_universal(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// Parse `hyprctl binds -j` JSON into normalized [`CompositorBinding`] entries active in
/// `active_submap` (`None` means the default/global keymap).
///
/// Handles both key-name bindings (`key: "T", keycode: 0`) and XKB keycode bindings
/// (`key: "", keycode: 28` → evdev `28 - 8 = 20 = KEY_T`), skips mouse-only bindings and
/// inactive submaps, and includes `submap_universal` bindings everywhere.
pub fn parse_hyprland_binds_json(
    bytes: &[u8],
    active_submap: Option<&str>,
) -> Result<Vec<CompositorBinding>> {
    let binds: Vec<HyprBind> =
        serde_json::from_slice(bytes).context("Failed to parse Hyprland binds JSON")?;
    let active_sub = active_submap
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"));

    let mut out = Vec::with_capacity(binds.len());
    for b in binds {
        if b.mouse || b.key.trim().to_ascii_lowercase().starts_with("mouse") {
            continue;
        }
        let sub = b.submap.trim();
        let submap_active =
            sub.is_empty() || is_submap_universal(&b.submap_universal) || active_sub == Some(sub);
        if !submap_active {
            continue;
        }
        let desc = if !b.description.trim().is_empty() {
            b.description.trim().to_string()
        } else {
            b.dispatcher.trim().to_string()
        };
        let mut mods = b.modmask & MOD_MASK;
        if b.catch_all {
            out.push(CompositorBinding {
                modmask: mods,
                key: None,
                catch_all: true,
                description: desc,
            });
            continue;
        }
        let key_opt = if !b.key.trim().is_empty() {
            match parse_hyprland_key_name(&b.key) {
                Some((k, extra)) => {
                    mods |= extra;
                    Some(k)
                }
                None => {
                    // Key our uinput parser cannot emit (e.g. XF86AudioRaiseVolume).
                    if b.keycode >= 8 {
                        Some(evdev::Key::new((b.keycode - 8) as u16))
                    } else {
                        continue;
                    }
                }
            }
        } else if b.keycode >= 8 {
            Some(evdev::Key::new((b.keycode - 8) as u16))
        } else if mods != 0 {
            None
        } else {
            continue;
        };
        out.push(CompositorBinding {
            modmask: mods,
            key: key_opt,
            catch_all: false,
            description: desc,
        });
    }
    Ok(out)
}

fn parse_windows(
    clients_json: &[u8],
    active_address: Option<Option<&str>>,
) -> Result<Vec<WindowInfo>> {
    let clients: Vec<HyprClient> =
        serde_json::from_slice(clients_json).context("Failed to parse Hyprland clients JSON")?;

    let mut windows = Vec::with_capacity(clients.len());
    for c in clients {
        if !c.mapped {
            continue;
        }
        let width = u32::try_from(c.size[0]).unwrap_or(0);
        let height = u32::try_from(c.size[1]).unwrap_or(0);
        // `Some(Some(addr))` => exact focused window;
        // `Some(None)` => `activewindow` returned `{}` (empty workspace: no window is focused);
        // `None` => `activewindow` IPC itself failed, fall back to `focusHistoryID == 0`.
        let focused = match active_address {
            Some(Some(addr)) => !addr.is_empty() && addr == c.address,
            Some(None) => false,
            None => c.focus_history_id == 0,
        };

        windows.push(WindowInfo {
            id: c.address,
            class: c.class,
            title: c.title,
            workspace: c.workspace.name,
            rect: Rect::new(c.at[0], c.at[1], width, height),
            focused,
            pid: c.pid,
        });
    }

    Ok(windows)
}

fn parse_desktop_bounds(monitors_json: &[u8]) -> Result<Rect> {
    let monitors: Vec<HyprMonitor> =
        serde_json::from_slice(monitors_json).context("Failed to parse Hyprland monitors JSON")?;

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut found = false;

    for m in monitors.into_iter().filter(|m| !m.disabled) {
        found = true;
        let scale = if m.scale.is_finite() && m.scale > 0.0 {
            m.scale
        } else {
            1.0
        };
        // Odd transforms (1, 3, 5, 7) are 90°/270° rotations that swap width and height.
        let (raw_w, raw_h) = if m.transform % 2 == 1 {
            (m.height, m.width)
        } else {
            (m.width, m.height)
        };
        let logical_w = ((raw_w as f64) / scale).round() as i32;
        let logical_h = ((raw_h as f64) / scale).round() as i32;

        min_x = min_x.min(m.x);
        min_y = min_y.min(m.y);
        max_x = max_x.max(m.x.saturating_add(logical_w));
        max_y = max_y.max(m.y.saturating_add(logical_h));
    }

    if !found {
        bail!("No enabled Hyprland monitors found");
    }

    let total_w = u32::try_from(max_x.checked_sub(min_x).context("Monitor width overflow")?)
        .context("Invalid monitor width")?;
    let total_h = u32::try_from(
        max_y
            .checked_sub(min_y)
            .context("Monitor height overflow")?,
    )
    .context("Invalid monitor height")?;
    Ok(Rect::new(min_x, min_y, total_w, total_h))
}

#[async_trait]
impl CompositorBackend for HyprlandBackend {
    fn name(&self) -> &'static str {
        "hyprland"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let (clients_res, active_res) = tokio::join!(
            self.query_json_bytes("clients"),
            self.query_json_bytes("activewindow")
        );
        let clients_json = clients_res?;
        let active_addr: Option<Option<String>> = match active_res {
            Ok(bytes) => match serde_json::from_slice::<HyprActiveWindow>(&bytes) {
                Ok(w) => Some(w.address.filter(|a| !a.is_empty())),
                Err(_) => None,
            },
            Err(_) => None,
        };

        parse_windows(
            &clients_json,
            active_addr.as_ref().map(|opt| opt.as_deref()),
        )
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let trimmed = window_id.trim();
        if trimmed.is_empty() {
            bail!("window_id must not be empty");
        }

        // The selector is interpolated into a Hyprland command (and, on Lua configs, into
        // Lua source), so only allow plain selector characters.
        if !is_safe_window_selector(trimmed) {
            bail!("Invalid window_id `{trimmed}` (expected e.g. 0x55563eb219f0 or class:kitty)");
        }
        let target = if trimmed.contains(':') {
            trimmed.to_string()
        } else {
            format!("address:{trimmed}")
        };

        let lua_payload = format!("hl.dsp.focus({{ window = \"{target}\" }})");
        if self.lua_dispatch.load(Ordering::Relaxed) {
            return self.dispatch_raw(&lua_payload).await;
        }

        match self.dispatch("focuswindow", &target).await {
            Ok(()) => Ok(()),
            // Hyprland >= 0.57 with a Lua config rejects legacy dispatcher syntax.
            Err(err) if is_lua_syntax_error(&format!("{err:#}")) => {
                self.lua_dispatch.store(true, Ordering::Relaxed);
                self.dispatch_raw(&lua_payload).await
            }
            Err(err) => Err(err),
        }
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        self.capture_screen_scaled(region, None).await
    }

    async fn set_window_geometry(
        &self,
        window_id: &str,
        position: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
    ) -> Result<Option<String>> {
        let id = window_id.trim();
        if id.contains(':') || !is_safe_window_selector(id) {
            bail!("Invalid window_id `{id}`");
        }
        let clients: Vec<HyprClient> =
            serde_json::from_slice(&self.query_json_bytes("clients").await?)
                .context("Failed to parse Hyprland clients JSON")?;
        check_floating(&clients, id)?;
        for (legacy, lua) in geometry_dispatches(id, position, size) {
            if !self.lua_dispatch.load(Ordering::Relaxed) {
                match self.dispatch_raw(&legacy).await {
                    Ok(()) => continue,
                    Err(err) if is_lua_syntax_error(&format!("{err:#}")) => {
                        self.lua_dispatch.store(true, Ordering::Relaxed);
                    }
                    Err(err) => return Err(err),
                }
            }
            self.dispatch_raw(&lua).await?;
        }
        Ok(None)
    }

    async fn move_window_to_workspace(&self, window_id: &str, workspace: &str) -> Result<bool> {
        let id = window_id.trim();
        if id.is_empty() || id.contains(':') || !is_safe_window_selector(id) {
            bail!("Invalid window_id `{id}`");
        }
        if !is_safe_workspace_name(workspace) {
            bail!("Invalid workspace name `{workspace}`");
        }
        let target = format!("address:{id}");
        let lua_payload =
            format!("hl.dsp.window.move({{ workspace = \"{workspace}\", window = \"{target}\" }})");
        if self.lua_dispatch.load(Ordering::Relaxed) {
            self.dispatch_raw(&lua_payload).await?;
            return Ok(true);
        }
        match self
            .dispatch("movetoworkspacesilent", &format!("{workspace},{target}"))
            .await
        {
            Ok(()) => Ok(true),
            Err(err) if is_lua_syntax_error(&format!("{err:#}")) => {
                self.lua_dispatch.store(true, Ordering::Relaxed);
                self.dispatch_raw(&lua_payload).await?;
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    async fn capture_screen_scaled(
        &self,
        region: Option<Rect>,
        scale_hint: Option<f64>,
    ) -> Result<RgbImage> {
        let (shot, uncover) =
            tokio::join!(capture_with_grim(region, scale_hint), self.uncover(region));
        let mut shot = shot?;
        // Best effort: a badge in the picture is better than no picture.
        if let Ok((shot_rect, windows)) = uncover {
            for (u, picture) in &windows {
                paint_window(&mut shot, shot_rect, picture, u);
            }
        }
        Ok(shot)
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        let monitors_json = self.query_json_bytes("monitors").await?;
        parse_desktop_bounds(&monitors_json)
    }

    async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
        let monitors_json = self.query_json_bytes("monitors").await?;
        parse_visible_workspaces(&monitors_json).map(Some)
    }

    async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        HyprlandBackend::cursor_pos(self).await.map(Some)
    }

    async fn key_bindings(&self) -> Result<Option<Vec<CompositorBinding>>> {
        let bytes = self.query_json_bytes("binds").await?;
        let active_submap = match self.query_json_bytes("submap").await {
            Ok(raw) => serde_json::from_slice::<String>(&raw)
                .ok()
                .or_else(|| Some(String::from_utf8_lossy(&raw).trim().to_string())),
            Err(_) => None,
        };
        let parsed = parse_hyprland_binds_json(&bytes, active_submap.as_deref())?;
        Ok(Some(parsed))
    }

    fn supports_window_events(&self) -> bool {
        self.event_socket_path.is_some()
    }

    async fn subscribe_window_events(
        &self,
        tx: UnboundedSender<WindowEvent>,
    ) -> Result<Option<JoinHandle<()>>> {
        let Some(event_path) = self.event_socket_path.clone() else {
            return Ok(None);
        };
        let backend = self.clone();
        let handle = tokio::spawn(async move {
            run_hypr_event_loop(backend, event_path, tx).await;
        });
        Ok(Some(handle))
    }
}

#[derive(Debug, Clone, Default)]
struct CachedWindow {
    class: String,
    title: String,
    workspace: String,
}

#[derive(Debug, PartialEq, Eq)]
enum HyprSocket2Event {
    OpenWindow {
        window_id: String,
        workspace: String,
        class: String,
        title: String,
    },
    CloseWindow {
        window_id: String,
    },
    ActiveWindowV2 {
        window_id: String,
    },
    WindowTitleV2 {
        window_id: String,
        title: String,
    },
    MoveWindowV2 {
        window_id: String,
        workspace: String,
    },
}

fn normalize_hypr_address(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
        format!("0x{}", &trimmed[2..])
    } else {
        format!("0x{trimmed}")
    }
}

fn parse_hypr_socket2_line(line: &str) -> Option<HyprSocket2Event> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let (event, data) = trimmed.split_once(">>")?;
    match event {
        "openwindow" => {
            let mut parts = data.splitn(4, ',');
            let addr = normalize_hypr_address(parts.next()?);
            if addr.is_empty() {
                return None;
            }
            let workspace = parts.next()?.to_string();
            let class = parts.next()?.to_string();
            let title = parts.next().unwrap_or("").to_string();
            Some(HyprSocket2Event::OpenWindow {
                window_id: addr,
                workspace,
                class,
                title,
            })
        }
        "closewindow" => {
            let addr = normalize_hypr_address(data);
            if addr.is_empty() {
                return None;
            }
            Some(HyprSocket2Event::CloseWindow { window_id: addr })
        }
        "activewindowv2" => {
            let addr = normalize_hypr_address(data);
            if addr.is_empty() {
                return None;
            }
            Some(HyprSocket2Event::ActiveWindowV2 { window_id: addr })
        }
        "windowtitlev2" => {
            let (raw_addr, title) = data.split_once(',')?;
            let addr = normalize_hypr_address(raw_addr);
            if addr.is_empty() {
                return None;
            }
            Some(HyprSocket2Event::WindowTitleV2 {
                window_id: addr,
                title: title.to_string(),
            })
        }
        "movewindowv2" => {
            let mut parts = data.splitn(3, ',');
            let addr = normalize_hypr_address(parts.next()?);
            let _ws_id = parts.next()?;
            let ws_name = parts.next()?.to_string();
            if addr.is_empty() {
                return None;
            }
            Some(HyprSocket2Event::MoveWindowV2 {
                window_id: addr,
                workspace: ws_name,
            })
        }
        _ => None,
    }
}

async fn seed_hypr_cache(backend: &HyprlandBackend, cache: &mut HashMap<String, CachedWindow>) {
    // Without the IPC socket `list_windows` would spawn `hyprctl` (seconds under load); the event
    // stream still fills the cache from `openwindow` lines.
    if backend.socket_path.is_none() {
        return;
    }
    if let Ok(windows) = backend.list_windows().await {
        for w in windows {
            cache.insert(
                w.id,
                CachedWindow {
                    class: w.class,
                    title: w.title,
                    workspace: w.workspace,
                },
            );
        }
    }
}

async fn run_hypr_event_loop(
    backend: HyprlandBackend,
    event_path: PathBuf,
    tx: UnboundedSender<WindowEvent>,
) {
    let mut cache: HashMap<String, CachedWindow> = HashMap::new();
    let mut backoff = Duration::from_millis(200);
    const MAX_BACKOFF: Duration = Duration::from_secs(2);

    while !tx.is_closed() {
        let stream = match UnixStream::connect(&event_path).await {
            Ok(s) => {
                backoff = Duration::from_millis(200);
                s
            }
            Err(_) => {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        seed_hypr_cache(&backend, &mut cache).await;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let Some(parsed) = parse_hypr_socket2_line(&line) else {
                        continue;
                    };
                    match parsed {
                        HyprSocket2Event::OpenWindow {
                            window_id,
                            workspace,
                            class,
                            title,
                        } => {
                            cache.insert(
                                window_id.clone(),
                                CachedWindow {
                                    class: class.clone(),
                                    title: title.clone(),
                                    workspace: workspace.clone(),
                                },
                            );
                            if tx
                                .send(WindowEvent {
                                    kind: WindowEventKind::Opened,
                                    window_id,
                                    class,
                                    title,
                                    workspace,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        HyprSocket2Event::CloseWindow { window_id } => {
                            let meta = cache.remove(&window_id).unwrap_or_default();
                            if tx
                                .send(WindowEvent {
                                    kind: WindowEventKind::Closed,
                                    window_id,
                                    class: meta.class,
                                    title: meta.title,
                                    workspace: meta.workspace,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        HyprSocket2Event::ActiveWindowV2 { window_id } => {
                            if !cache.contains_key(&window_id) {
                                seed_hypr_cache(&backend, &mut cache).await;
                            }
                            let meta = cache.get(&window_id).cloned().unwrap_or_default();
                            if tx
                                .send(WindowEvent {
                                    kind: WindowEventKind::Focused,
                                    window_id,
                                    class: meta.class,
                                    title: meta.title,
                                    workspace: meta.workspace,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        HyprSocket2Event::WindowTitleV2 { window_id, title } => {
                            cache.entry(window_id).or_default().title = title;
                        }
                        HyprSocket2Event::MoveWindowV2 {
                            window_id,
                            workspace,
                        } => {
                            cache.entry(window_id).or_default().workspace = workspace;
                        }
                    }
                }
                Err(_) => break,
            }
        }

        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

#[derive(Deserialize)]
struct HyprMonitorWorkspaces {
    #[serde(default)]
    disabled: bool,
    #[serde(rename = "activeWorkspace", default)]
    active: Option<HyprWorkspaceRef>,
    #[serde(rename = "specialWorkspace", default)]
    special: Option<HyprWorkspaceRef>,
}

/// Active (and shown special) workspace names of every enabled monitor.
fn parse_visible_workspaces(monitors_json: &[u8]) -> Result<Vec<String>> {
    let monitors: Vec<HyprMonitorWorkspaces> =
        serde_json::from_slice(monitors_json).context("Failed to parse Hyprland monitors JSON")?;
    let mut names = Vec::new();
    for m in monitors.into_iter().filter(|m| !m.disabled) {
        for ws in [m.active, m.special].into_iter().flatten() {
            if !ws.name.is_empty() && !names.contains(&ws.name) {
                names.push(ws.name);
            }
        }
    }
    Ok(names)
}

/// Only a floating window can be placed; a tiled one stays where the layout puts it.
fn check_floating(clients: &[HyprClient], address: &str) -> Result<()> {
    let Some(c) = clients.iter().find(|c| c.address == address) else {
        bail!("Window `{address}` not found");
    };
    if c.fullscreen > 0 {
        bail!("`{}` is fullscreen: it was not changed", c.class);
    }
    if !c.floating {
        bail!(
            "`{}` is tiled: Hyprland's layout decides where it is, so it was not changed (only floating windows can be moved or resized)",
            c.class
        );
    }
    Ok(())
}

/// The dispatches for a new geometry, resize first: `(legacy, Lua)` syntax of each.
fn geometry_dispatches(
    address: &str,
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
) -> Vec<(String, String)> {
    let target = format!("address:{address}");
    let one = |legacy: &str, lua: &str, x: i64, y: i64| {
        (
            format!("{legacy} exact {x} {y},{target}"),
            format!(
                "hl.dsp.window.{lua}({{ x = {x}, y = {y}, relative = false, window = \"{target}\" }})"
            ),
        )
    };
    let size = size.map(|(w, h)| one("resizewindowpixel", "resize", w.into(), h.into()));
    let pos = position.map(|(x, y)| one("movewindowpixel", "move", x.into(), y.into()));
    size.into_iter().chain(pos).collect()
}

/// Window selectors are restricted to characters that cannot escape a Hyprland
/// command or a Lua string literal.
fn is_safe_window_selector(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.' | ' '))
}

/// Workspace names interpolated into a dispatch (and Lua source): plain characters only.
fn is_safe_workspace_name(ws: &str) -> bool {
    !ws.is_empty()
        && ws.len() <= 64
        && ws
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_lua_syntax_error(msg: &str) -> bool {
    msg.contains("hl.dispatch") || msg.contains("dispatch in lua")
}

/// Zero-extra-allocation decoder for binary PPM (`P6`) frames from `grim -t ppm -`
/// and `import ... ppm:-`. Shifts pixel bytes in-place with `copy_within` and transfers
/// ownership of the buffer directly into `RgbImage::from_raw`.
pub(crate) fn decode_ppm_p6_to_rgb(mut data: Vec<u8>) -> Result<RgbImage> {
    let mut idx = 0usize;

    let read_token = |buf: &[u8], idx: &mut usize| -> Result<String> {
        loop {
            while *idx < buf.len() && buf[*idx].is_ascii_whitespace() {
                *idx += 1;
            }
            if *idx < buf.len() && buf[*idx] == b'#' {
                while *idx < buf.len() && buf[*idx] != b'\n' {
                    *idx += 1;
                }
            } else {
                break;
            }
        }
        let start = *idx;
        while *idx < buf.len() && !buf[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
        if start == *idx {
            bail!("Unexpected EOF while parsing PPM header");
        }
        Ok(String::from_utf8_lossy(&buf[start..*idx]).into_owned())
    };

    let magic = read_token(&data, &mut idx)?;
    if magic != "P6" {
        bail!("Expected binary PPM `P6`, got `{magic}`");
    }
    let width: u32 = read_token(&data, &mut idx)?
        .parse()
        .context("Invalid PPM width")?;
    let height: u32 = read_token(&data, &mut idx)?
        .parse()
        .context("Invalid PPM height")?;
    let maxval: u32 = read_token(&data, &mut idx)?
        .parse()
        .context("Invalid PPM maxval")?;
    if maxval != 255 {
        bail!("Unsupported PPM maxval {maxval} (expected 255)");
    }

    // Exactly one whitespace byte separates maxval from raw RGB pixel bytes.
    if idx >= data.len() || !data[idx].is_ascii_whitespace() {
        bail!("Malformed PPM header separator");
    }
    idx += 1;

    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .context("PPM dimensions overflow")?;
    let expected_rgb_bytes = pixel_count
        .checked_mul(3)
        .context("PPM byte length overflow")?;
    let end = idx
        .checked_add(expected_rgb_bytes)
        .context("PPM data end offset overflow")?;
    if end > data.len() {
        bail!("Truncated PPM pixel data");
    }

    data.copy_within(idx..end, 0);
    data.truncate(expected_rgb_bytes);

    RgbImage::from_raw(width, height, data).ok_or_else(|| anyhow!("Failed to construct RgbImage"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn our_badge_is_replaced_by_the_windows_under_it() {
        let layers =
            br#"{"eDP-1":{"levels":{"1":[{"x":0,"y":0,"w":200,"h":20,"namespace":"waybar"}],
            "3":[{"x":0,"y":0,"w":200,"h":6,"namespace":"linux-desktop-mcp-overlay"},
                 {"x":40,"y":10,"w":40,"h":20,"namespace":"linux-desktop-mcp-badge"}]}}}"#;
        let monitors = br#"[{"activeWorkspace":{"name":"9"},"specialWorkspace":{"name":""}}]"#;
        let client = |id: &str, ws: &str, at: &str, float: bool, extra: &str| {
            format!(
                r#"{{"address":"0x{id}","at":{at},"size":[100,100],"workspace":{{"name":"{ws}"}},
                "class":"a","title":"t","pid":1,"floating":{float},"stableId":"{id}"{extra}}}"#
            )
        };
        let clients = format!(
            "[{},{},{},{},{}]",
            client("f1", "9", "[60,0]", true, ""),
            client("a1", "9", "[0,20]", false, ""),
            client("b1", "1", "[0,20]", false, ""),
            client("c1", "9", "[0,20]", false, r#","hidden":true"#),
            client("zz", "9", "[0,20]", false, ""),
        );
        let plan = plan_uncover(layers, clients.as_bytes(), monitors, None).unwrap();
        // Tiled first, then the floating window on top of it; hidden, off-screen and
        // unaddressable windows are skipped. The gap above the tiled window stays as it is.
        assert_eq!(plan.len(), 2, "{plan:?}");
        assert_eq!(plan[0].stable_id, "a1");
        assert_eq!(plan[0].areas, vec![Rect::new(40, 20, 40, 10)]);
        assert_eq!(plan[1].stable_id, "f1");
        assert_eq!(plan[1].areas, vec![Rect::new(60, 10, 20, 20)]);
        // A capture elsewhere needs nothing.
        let away = Some(Rect::new(0, 60, 50, 20));
        assert!(
            plan_uncover(layers, clients.as_bytes(), monitors, away)
                .unwrap()
                .is_empty()
        );

        // Half-scale screenshot of 20,0 100x50; the window's picture has twice its logical size.
        let mut shot = RgbImage::from_pixel(50, 25, image::Rgb([9, 9, 9]));
        let mut picture = RgbImage::from_pixel(200, 200, image::Rgb([1, 1, 1]));
        for y in 0..200 {
            for x in 100..200 {
                picture.put_pixel(x, y, image::Rgb([2, 2, 2]));
            }
        }
        paint_window(&mut shot, Rect::new(20, 0, 100, 50), &picture, &plan[0]);
        assert_eq!(shot.get_pixel(10, 9).0, [9, 9, 9]);
        assert_eq!(shot.get_pixel(9, 12).0, [9, 9, 9]);
        assert_eq!(shot.get_pixel(10, 10).0, [1, 1, 1]);
        assert_eq!(shot.get_pixel(14, 14).0, [1, 1, 1]);
        assert_eq!(shot.get_pixel(15, 14).0, [2, 2, 2]);
        assert_eq!(shot.get_pixel(29, 14).0, [2, 2, 2]);
        assert_eq!(shot.get_pixel(30, 14).0, [9, 9, 9]);
        assert_eq!(shot.get_pixel(20, 15).0, [9, 9, 9]);
    }

    #[test]
    fn parses_visible_workspaces_from_monitors() {
        let json = br#"[
            { "name": "eDP-1", "disabled": false,
              "activeWorkspace": { "id": 3, "name": "3" },
              "specialWorkspace": { "id": 0, "name": "" } },
            { "name": "HDMI-A-1", "disabled": false,
              "activeWorkspace": { "id": 9, "name": "9" },
              "specialWorkspace": { "id": -98, "name": "special:scratch" } },
            { "name": "DP-2", "disabled": true,
              "activeWorkspace": { "id": 5, "name": "5" } }
        ]"#;
        assert_eq!(
            parse_visible_workspaces(json).unwrap(),
            vec!["3", "9", "special:scratch"]
        );
    }

    use super::*;
    use tokio::net::UnixListener;

    #[test]
    fn places_only_floating_windows_in_both_dispatch_syntaxes() {
        assert_eq!(
            geometry_dispatches("0xab", Some((-5, 20)), Some((800, 600))),
            [
                (
                    "resizewindowpixel exact 800 600,address:0xab".to_string(),
                    "hl.dsp.window.resize({ x = 800, y = 600, relative = false, window = \"address:0xab\" })"
                        .to_string()
                ),
                (
                    "movewindowpixel exact -5 20,address:0xab".to_string(),
                    "hl.dsp.window.move({ x = -5, y = 20, relative = false, window = \"address:0xab\" })"
                        .to_string()
                ),
            ]
        );
        let clients: Vec<HyprClient> = serde_json::from_str(
            r#"[{"address":"0x1","at":[0,0],"size":[9,9],"workspace":{"name":"1"},"class":"t","title":"","pid":1},
                {"address":"0x2","at":[0,0],"size":[9,9],"workspace":{"name":"1"},"class":"f","title":"","pid":1,"floating":true},
                {"address":"0x3","at":[0,0],"size":[9,9],"workspace":{"name":"1"},"class":"s","title":"","pid":1,"floating":true,"fullscreen":2}]"#,
        )
        .unwrap();
        let err = |a| check_floating(&clients, a).unwrap_err().to_string();
        assert!(err("0x1").contains("tiled"));
        assert!(err("0x3").contains("fullscreen"));
        assert!(err("0x9").contains("not found"));
        assert!(check_floating(&clients, "0x2").is_ok());
    }

    #[test]
    fn validates_window_selectors_and_detects_lua_errors() {
        assert!(is_safe_window_selector("0x55563eb219f0"));
        assert!(is_safe_window_selector("class:org.gnome.TextEditor"));
        assert!(!is_safe_window_selector("x\" }) os.execute(\"rm"));
        assert!(!is_safe_window_selector(""));
        assert!(is_lua_syntax_error(
            "error: 3 [string \"return hl.dispatch(focuswindow ...\"]:1: ')' expected"
        ));
        assert!(!is_lua_syntax_error("no such window"));
        assert!(is_safe_workspace_name("9") && is_safe_workspace_name("dev-2"));
        for bad in ["", "9 silent", "9\")", "a,b", "x\ny"] {
            assert!(!is_safe_workspace_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn validates_instance_signature_and_grim_scale() {
        assert!(is_safe_instance_signature("abc123_1700000000"));
        assert!(!is_safe_instance_signature(""));
        assert!(!is_safe_instance_signature("../etc"));
        assert!(!is_safe_instance_signature("a/b"));
        assert!(!is_safe_instance_signature("a\\b"));

        assert_eq!(format_grim_scale(Some(0.5)), Some("0.5000".to_string()));
        assert_eq!(format_grim_scale(Some(1.0)), None);
        assert_eq!(format_grim_scale(Some(0.05)), None);
        assert_eq!(format_grim_scale(Some(f64::NAN)), None);
        assert_eq!(format_grim_scale(Some(f64::INFINITY)), None);
        assert_eq!(format_grim_scale(None), None);
    }

    #[test]
    fn decodes_ppm_p6_in_place_to_rgb() {
        let mut ppm = b"P6\n# test comment\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[10, 20, 30, 40, 50, 60]);
        let img = decode_ppm_p6_to_rgb(ppm).unwrap();
        assert_eq!(img.dimensions(), (2, 1));
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(img.get_pixel(1, 0).0, [40, 50, 60]);
    }

    #[test]
    fn rejects_truncated_or_overflowing_ppm() {
        let truncated = b"P6\n2 2\n255\n\x01\x02\x03".to_vec();
        assert!(decode_ppm_p6_to_rgb(truncated).is_err());

        let huge = b"P6\n4294967295 4294967295\n255\n".to_vec();
        assert!(decode_ppm_p6_to_rgb(huge).is_err());
    }

    #[test]
    fn parses_hyprland_clients_and_active_focus() {
        let sample = br#"[
            {
                "address": "0x55563eb219f0",
                "mapped": true,
                "at": [22, 22],
                "size": [1876, 1036],
                "workspace": { "id": 3, "name": "3" },
                "class": "kitty",
                "title": "Terminal",
                "pid": 165063,
                "focusHistoryID": 1
            },
            {
                "address": "0x55563f2edb30",
                "mapped": false,
                "at": [0, 0],
                "size": [100, 100],
                "workspace": { "id": 1, "name": "1" },
                "class": "hidden",
                "title": "Hidden",
                "pid": 100,
                "focusHistoryID": 2
            }
        ]"#;

        let windows = parse_windows(sample, Some(Some("0x55563eb219f0"))).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "0x55563eb219f0");
        assert_eq!(windows[0].class, "kitty");
        assert_eq!(windows[0].workspace, "3");
        assert_eq!(windows[0].rect, Rect::new(22, 22, 1876, 1036));
        assert!(windows[0].focused);
        assert_eq!(windows[0].pid, Some(165063));

        // Empty workspace (`activewindow` succeeded with `{}` -> `Some(None)`): NO window is focused,
        // even when multiple background windows carry `focusHistoryID: 0`.
        let multi = br#"[
            { "address": "0x1", "mapped": true, "at": [0,0], "size": [100,100], "workspace": {"name":"1"}, "class": "kitty", "title": "a", "focusHistoryID": 0 },
            { "address": "0x2", "mapped": true, "at": [0,0], "size": [100,100], "workspace": {"name":"2"}, "class": "kitty", "title": "b", "focusHistoryID": 0 }
        ]"#;
        let none_focused = parse_windows(multi, Some(None)).unwrap();
        assert!(none_focused.iter().all(|w| !w.focused));
    }

    #[test]
    fn parses_multi_monitor_and_negative_origin_bounds() {
        let sample = br#"[
            { "x": -1920, "y": 0, "width": 1920, "height": 1080, "scale": 1.0, "transform": 0, "disabled": false },
            { "x": 0, "y": 0, "width": 2560, "height": 1440, "scale": 2.0, "transform": 0, "disabled": false },
            { "x": 9999, "y": 0, "width": 800, "height": 600, "scale": 1.0, "transform": 0, "disabled": true }
        ]"#;

        let bounds = parse_desktop_bounds(sample).unwrap();
        assert_eq!(bounds, Rect::new(-1920, 0, 3200, 1080));

        // Zero or negative scales defensively fall back to 1.0.
        let bad_scale = br#"[
            { "x": 0, "y": 0, "width": 1920, "height": 1080, "scale": 0.0, "transform": 0, "disabled": false }
        ]"#;
        assert_eq!(
            parse_desktop_bounds(bad_scale).unwrap(),
            Rect::new(0, 0, 1920, 1080)
        );
    }

    #[tokio::test]
    async fn caches_lua_dispatch_mode_after_first_syntax_error() {
        let sock_path =
            std::env::temp_dir().join(format!("ldm-hypr-lua-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut cmd = String::new();
                stream.read_to_string(&mut cmd).await.unwrap();
                let reply = if cmd.starts_with("dispatch focuswindow ") {
                    "error: 3 [string \"return hl.dispatch(focuswindow ...\"]:1: ')' expected"
                } else {
                    "ok"
                };
                received.push(cmd);
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            received
        });

        let backend = HyprlandBackend::with_socket_path(Some(sock_path.clone()));
        backend.focus_window("0xabc").await.unwrap();
        backend.focus_window("0xdef").await.unwrap();

        let cmds = server.await.unwrap();
        let _ = std::fs::remove_file(&sock_path);
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0], "dispatch focuswindow address:0xabc");
        assert_eq!(
            cmds[1],
            "dispatch hl.dsp.focus({ window = \"address:0xabc\" })"
        );
        // Second call went straight to Lua dispatch in 1 RTT!
        assert_eq!(
            cmds[2],
            "dispatch hl.dsp.focus({ window = \"address:0xdef\" })"
        );
    }

    #[test]
    fn parses_hyprland_socket2_event_lines() {
        assert_eq!(
            parse_hypr_socket2_line("openwindow>>55a1,9,gtk3_app.py,Orders, #4821\n"),
            Some(HyprSocket2Event::OpenWindow {
                window_id: "0x55a1".into(),
                workspace: "9".into(),
                class: "gtk3_app.py".into(),
                title: "Orders, #4821".into(),
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("activewindowv2>>55a1\n"),
            Some(HyprSocket2Event::ActiveWindowV2 {
                window_id: "0x55a1".into(),
            })
        );
        assert_eq!(parse_hypr_socket2_line("activewindowv2>>\n"), None);
        assert_eq!(
            parse_hypr_socket2_line("windowtitlev2>>55a1,LOADED, now\n"),
            Some(HyprSocket2Event::WindowTitleV2 {
                window_id: "0x55a1".into(),
                title: "LOADED, now".into(),
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("movewindowv2>>55a1,9,9\n"),
            Some(HyprSocket2Event::MoveWindowV2 {
                window_id: "0x55a1".into(),
                workspace: "9".into(),
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("closewindow>>0x55a1\n"),
            Some(HyprSocket2Event::CloseWindow {
                window_id: "0x55a1".into(),
            })
        );
        assert_eq!(parse_hypr_socket2_line("workspace>>9\n"), None);
    }

    #[tokio::test]
    async fn streams_hyprland_window_events_over_socket2() {
        let ev_sock =
            std::env::temp_dir().join(format!("ldm-hypr-socket2-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&ev_sock);
        let listener = UnixListener::bind(&ev_sock).unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let feed = concat!(
                "openwindow>>55a1,9,TestApp,First, Title\n",
                "windowtitlev2>>55a1,Renamed Title\n",
                "activewindowv2>>55a1\n",
                "closewindow>>55a1\n",
            );
            stream.write_all(feed.as_bytes()).await.unwrap();
            // Keep open briefly until receiver drains.
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let backend = HyprlandBackend::with_socket_paths(None, Some(ev_sock.clone()));
        assert!(backend.supports_window_events());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = backend.subscribe_window_events(tx).await.unwrap().unwrap();

        let e1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let e2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let e3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();

        handle.abort();
        let _ = server.await;
        let _ = std::fs::remove_file(&ev_sock);

        assert_eq!(
            e1,
            WindowEvent {
                kind: WindowEventKind::Opened,
                window_id: "0x55a1".into(),
                class: "TestApp".into(),
                title: "First, Title".into(),
                workspace: "9".into(),
            }
        );
        assert_eq!(
            e2,
            WindowEvent {
                kind: WindowEventKind::Focused,
                window_id: "0x55a1".into(),
                class: "TestApp".into(),
                title: "Renamed Title".into(),
                workspace: "9".into(),
            }
        );
        assert_eq!(
            e3,
            WindowEvent {
                kind: WindowEventKind::Closed,
                window_id: "0x55a1".into(),
                class: "TestApp".into(),
                title: "Renamed Title".into(),
                workspace: "9".into(),
            }
        );
    }

    #[test]
    fn parses_recorded_hyprland_binds_json_including_ctrl_alt_t_keycodes_and_submaps() {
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
                "description": "Keycode Alt+P",
                "dispatcher": "exec", "arg": "launcher"
            },
            {
                "locked": false, "mouse": true, "release": false, "repeat": false,
                "modmask": 64, "submap": "", "submap_universal": "false",
                "key": "mouse:272", "keycode": 0, "catch_all": false,
                "description": "Move window",
                "dispatcher": "movewindow", "arg": ""
            },
            {
                "locked": false, "mouse": false, "release": false, "repeat": false,
                "modmask": 0, "submap": "", "submap_universal": "false",
                "key": "XF86AudioRaiseVolume", "keycode": 0, "catch_all": false,
                "description": "Raise volume",
                "dispatcher": "exec", "arg": "wpctl"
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
                "description": "Universal kill",
                "dispatcher": "exec", "arg": "panic"
            }
        ]"#;

        // Default submap: includes Ctrl+Alt+T, Alt+code:33 (KEY_P), and submap_universal Ctrl+F12;
        // excludes mouse, XF86 media key, and inactive `resize` submap's Escape.
        let default_binds = parse_hyprland_binds_json(recorded, Some("default")).unwrap();
        assert_eq!(default_binds.len(), 3, "{default_binds:?}");
        assert_eq!(default_binds[0].modmask, 12);
        assert_eq!(default_binds[0].key, Some(evdev::Key::KEY_T));
        assert_eq!(default_binds[0].description, "Open Select Window Menu");
        assert_eq!(default_binds[1].modmask, 8);
        assert_eq!(default_binds[1].key, Some(evdev::Key::KEY_P));
        assert_eq!(default_binds[2].modmask, 4);
        assert_eq!(default_binds[2].key, Some(evdev::Key::KEY_F12));

        // When `resize` submap IS active, Escape is also included.
        let resize_binds = parse_hyprland_binds_json(recorded, Some("resize")).unwrap();
        assert_eq!(resize_binds.len(), 4);
        assert!(
            resize_binds
                .iter()
                .any(|b| b.key == Some(evdev::Key::KEY_ESC))
        );
    }
}
