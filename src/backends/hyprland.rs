use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use image::RgbaImage;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;

use crate::backends::CompositorBackend;
use crate::types::{Rect, WindowInfo};

/// Hyprland compositor backend using Hyprland's UNIX IPC socket (with `hyprctl` fallback)
/// and `grim` for Wayland screen capture.
#[derive(Debug, Clone)]
pub struct HyprlandBackend {
    socket_path: Option<PathBuf>,
}

impl HyprlandBackend {
    /// Create a Hyprland backend using `XDG_RUNTIME_DIR` and `HYPRLAND_INSTANCE_SIGNATURE`.
    pub fn from_env() -> Result<Self> {
        let socket_path = match (
            env::var_os("XDG_RUNTIME_DIR"),
            env::var_os("HYPRLAND_INSTANCE_SIGNATURE"),
        ) {
            (Some(runtime_dir), Some(sig)) => {
                let path = PathBuf::from(runtime_dir)
                    .join("hypr")
                    .join(sig)
                    .join(".socket.sock");
                if path.exists() { Some(path) } else { None }
            }
            _ => None,
        };

        Ok(Self { socket_path })
    }

    /// Return the resolved Hyprland IPC socket path, if available.
    pub fn socket_path(&self) -> Option<&PathBuf> {
        self.socket_path.as_ref()
    }

    /// Send a raw command over Hyprland's `.socket.sock` and return raw bytes.
    async fn send_socket_command_bytes(&self, cmd: &str) -> Result<Vec<u8>> {
        let path = self
            .socket_path
            .as_ref()
            .ok_or_else(|| anyhow!("Hyprland IPC socket path is unavailable"))?;

        let mut stream = UnixStream::connect(path).await.with_context(|| {
            format!("Failed to connect to Hyprland socket at {}", path.display())
        })?;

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

        Ok(buf)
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

        let output = Command::new("hyprctl")
            .args([command, "-j"])
            .output()
            .await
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
            if let Ok(resp) = self.send_socket_command_bytes(&socket_cmd).await {
                let text = String::from_utf8_lossy(&resp);
                let trimmed = text.trim();
                if trimmed == "ok" {
                    return Ok(());
                }
                bail!("Hyprland dispatch `{payload}` returned error: {trimmed}");
            }
        }

        let output = Command::new("hyprctl")
            .args(["dispatch", payload])
            .output()
            .await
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

fn parse_windows(clients_json: &[u8], active_address: Option<&str>) -> Result<Vec<WindowInfo>> {
    let clients: Vec<HyprClient> =
        serde_json::from_slice(clients_json).context("Failed to parse Hyprland clients JSON")?;

    let mut windows = Vec::with_capacity(clients.len());
    for c in clients {
        if !c.mapped {
            continue;
        }
        let width = u32::try_from(c.size[0]).unwrap_or(0);
        let height = u32::try_from(c.size[1]).unwrap_or(0);
        let focused = match active_address {
            Some(addr) => !addr.is_empty() && addr == c.address,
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
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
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
        max_x = max_x.max(m.x + logical_w);
        max_y = max_y.max(m.y + logical_h);
    }

    if !found {
        bail!("No enabled Hyprland monitors found");
    }

    let total_w = u32::try_from(max_x - min_x).context("Invalid monitor width")?;
    let total_h = u32::try_from(max_y - min_y).context("Invalid monitor height")?;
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
        let active_addr = match active_res {
            Ok(bytes) => serde_json::from_slice::<HyprActiveWindow>(&bytes)
                .ok()
                .and_then(|w| w.address),
            Err(_) => None,
        };

        parse_windows(&clients_json, active_addr.as_deref())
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

        match self.dispatch("focuswindow", &target).await {
            Ok(()) => Ok(()),
            // Hyprland >= 0.57 with a Lua config rejects legacy dispatcher syntax.
            Err(err) if is_lua_syntax_error(&format!("{err:#}")) => {
                self.dispatch_raw(&format!("hl.dsp.focus({{ window = \"{target}\" }})"))
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbaImage> {
        let mut cmd = Command::new("grim");
        if let Some(rect) = region {
            if !rect.is_non_empty() {
                bail!("Capture region must have non-zero width and height");
            }
            cmd.args(["-g", &rect.to_grim_geometry()]);
        }
        // Use uncompressed PPM (`-t ppm`) instead of PNG to avoid zlib encode/decode
        // overhead, and parse the P6 header directly into a single RgbaImage (saves ~12 MB RSS @ 1080p).
        cmd.args(["-t", "ppm", "-"]);

        let output = cmd
            .output()
            .await
            .context("Failed to execute `grim` (is `grim` installed?)")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`grim` exited with {}: {}", output.status, stderr.trim());
        }

        decode_ppm_p6_to_rgba(&output.stdout)
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        let monitors_json = self.query_json_bytes("monitors").await?;
        parse_desktop_bounds(&monitors_json)
    }
}

/// Window selectors are restricted to characters that cannot escape a Hyprland
/// command or a Lua string literal.
fn is_safe_window_selector(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.' | ' '))
}

fn is_lua_syntax_error(msg: &str) -> bool {
    msg.contains("hl.dispatch") || msg.contains("dispatch in lua")
}

/// Fast single-allocation decoder for binary PPM (`P6`) frames from `grim -t ppm -`.
/// Avoids `image`'s intermediate `RgbImage` buffer (~6.2 MB @ 1080p) and `pnm` feature bloat.
pub(crate) fn decode_ppm_p6_to_rgba(data: &[u8]) -> Result<RgbaImage> {
    let mut idx = 0usize;

    let read_token = |data: &[u8], idx: &mut usize| -> Result<String> {
        loop {
            while *idx < data.len() && data[*idx].is_ascii_whitespace() {
                *idx += 1;
            }
            if *idx < data.len() && data[*idx] == b'#' {
                while *idx < data.len() && data[*idx] != b'\n' {
                    *idx += 1;
                }
            } else {
                break;
            }
        }
        let start = *idx;
        while *idx < data.len() && !data[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
        if start == *idx {
            bail!("Unexpected EOF while parsing PPM header");
        }
        Ok(String::from_utf8_lossy(&data[start..*idx]).into_owned())
    };

    let magic = read_token(data, &mut idx)?;
    if magic != "P6" {
        bail!("Expected binary PPM `P6`, got `{magic}`");
    }
    let width: u32 = read_token(data, &mut idx)?
        .parse()
        .context("Invalid PPM width")?;
    let height: u32 = read_token(data, &mut idx)?
        .parse()
        .context("Invalid PPM height")?;
    let maxval: u32 = read_token(data, &mut idx)?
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
    let rgb = data
        .get(idx..idx + expected_rgb_bytes)
        .ok_or_else(|| anyhow!("Truncated PPM pixel data"))?;

    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for chunk in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
    }

    RgbaImage::from_raw(width, height, rgba).ok_or_else(|| anyhow!("Failed to construct RgbaImage"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn decodes_ppm_p6_directly_to_rgba() {
        let mut ppm = b"P6\n# test comment\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[10, 20, 30, 40, 50, 60]);
        let img = decode_ppm_p6_to_rgba(&ppm).unwrap();
        assert_eq!(img.dimensions(), (2, 1));
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [40, 50, 60, 255]);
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

        let windows = parse_windows(sample, Some("0x55563eb219f0")).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "0x55563eb219f0");
        assert_eq!(windows[0].class, "kitty");
        assert_eq!(windows[0].workspace, "3");
        assert_eq!(windows[0].rect, Rect::new(22, 22, 1876, 1036));
        assert!(windows[0].focused);
        assert_eq!(windows[0].pid, Some(165063));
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
    }
}
