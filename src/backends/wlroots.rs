use std::env;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use image::RgbImage;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;

use crate::backends::CompositorBackend;
use crate::backends::hyprland::capture_with_grim;
use crate::types::{Rect, WindowInfo};

const IPC_MAGIC: &[u8; 6] = b"i3-ipc";
const IPC_HEADER_LEN: usize = 14;
const IPC_RUN_COMMAND: u32 = 0;
const IPC_GET_OUTPUTS: u32 = 3;
const IPC_GET_TREE: u32 = 4;
const IPC_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_IPC_PAYLOAD: usize = 32 * 1024 * 1024;

#[allow(dead_code)]
enum SocketError {
    Connect(anyhow::Error),
    Io(anyhow::Error),
}

/// Sway / wlroots backend using direct `$SWAYSOCK` `i3-ipc` binary framing (with `swaymsg`
/// fallback) and `grim -t ppm -`.
#[derive(Debug, Clone)]
pub struct SwayBackend {
    socket_path: Option<PathBuf>,
}

impl Default for SwayBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SwayBackend {
    pub fn new() -> Self {
        let socket_path = env::var_os("SWAYSOCK")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self { socket_path }
    }

    #[cfg(test)]
    fn with_socket_path(socket_path: Option<PathBuf>) -> Self {
        Self { socket_path }
    }

    async fn send_i3_ipc(
        &self,
        msg_type: u32,
        payload: &[u8],
    ) -> std::result::Result<Vec<u8>, SocketError> {
        let path = self
            .socket_path
            .as_ref()
            .ok_or_else(|| SocketError::Connect(anyhow!("SWAYSOCK is not set")))?;

        let frame = encode_i3_ipc(msg_type, payload).map_err(SocketError::Connect)?;

        let mut stream = tokio::time::timeout(IPC_TIMEOUT, UnixStream::connect(path))
            .await
            .map_err(|_| {
                SocketError::Connect(anyhow!(
                    "Timed out connecting to Sway IPC socket at {}",
                    path.display()
                ))
            })?
            .with_context(|| format!("Failed to connect to Sway IPC socket at {}", path.display()))
            .map_err(SocketError::Connect)?;

        let io_fut = async {
            stream
                .write_all(&frame)
                .await
                .context("Failed to write i3-ipc frame")?;

            let mut header = [0u8; IPC_HEADER_LEN];
            stream
                .read_exact(&mut header)
                .await
                .context("Failed to read i3-ipc response header")?;
            let (resp_len, _resp_type) = decode_i3_ipc_header(&header)?;
            let resp_len = resp_len as usize;
            if resp_len > MAX_IPC_PAYLOAD {
                bail!("Sway IPC response payload too large ({resp_len} bytes)");
            }

            let mut body = vec![0u8; resp_len];
            stream
                .read_exact(&mut body)
                .await
                .context("Failed to read i3-ipc response body")?;
            Ok::<Vec<u8>, anyhow::Error>(body)
        };

        tokio::time::timeout(IPC_TIMEOUT, io_fut)
            .await
            .map_err(|_| {
                SocketError::Io(anyhow!(
                    "Timed out waiting for Sway IPC response after {}s",
                    IPC_TIMEOUT.as_secs()
                ))
            })?
            .map_err(SocketError::Io)
    }

    async fn query_ipc_json(&self, msg_type: u32, swaymsg_type: &str) -> Result<Vec<u8>> {
        if self.socket_path.is_some()
            && let Ok(bytes) = self.send_i3_ipc(msg_type, b"").await
        {
            return Ok(bytes);
        }

        let mut cmd = Command::new("swaymsg");
        cmd.args(["-t", swaymsg_type, "--raw"]).kill_on_drop(true);
        let output = tokio::time::timeout(IPC_TIMEOUT, cmd.output())
            .await
            .with_context(|| format!("Timed out executing `swaymsg -t {swaymsg_type}`"))?
            .with_context(|| format!("Failed to execute `swaymsg -t {swaymsg_type}`"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`swaymsg -t {swaymsg_type}` failed: {}", stderr.trim());
        }
        Ok(output.stdout)
    }

    async fn run_command(&self, command: &str) -> Result<()> {
        if self.socket_path.is_some() {
            match self.send_i3_ipc(IPC_RUN_COMMAND, command.as_bytes()).await {
                Ok(resp) => return parse_run_command_reply(&resp, command),
                // Avoid double-dispatch if the command was already sent over the socket.
                Err(SocketError::Io(err)) => return Err(err),
                Err(SocketError::Connect(_)) => {}
            }
        }

        let mut cmd = Command::new("swaymsg");
        cmd.args(["-t", "command", "--", command])
            .kill_on_drop(true);
        let output = tokio::time::timeout(IPC_TIMEOUT, cmd.output())
            .await
            .with_context(|| format!("Timed out executing `swaymsg {command}`"))?
            .context("Failed to execute `swaymsg` command")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`swaymsg {command}` failed: {}", stderr.trim());
        }
        Ok(())
    }
}

fn encode_i3_ipc(msg_type: u32, payload: &[u8]) -> Result<Vec<u8>> {
    let len = u32::try_from(payload.len()).context("i3-ipc payload exceeds u32::MAX")?;
    let mut frame = Vec::with_capacity(IPC_HEADER_LEN + payload.len());
    frame.extend_from_slice(IPC_MAGIC);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&msg_type.to_le_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

fn decode_i3_ipc_header(header: &[u8; IPC_HEADER_LEN]) -> Result<(u32, u32)> {
    if &header[0..6] != IPC_MAGIC {
        bail!("Invalid i3-ipc response magic");
    }
    let len = u32::from_le_bytes([header[6], header[7], header[8], header[9]]);
    let msg_type = u32::from_le_bytes([header[10], header[11], header[12], header[13]]);
    Ok((len, msg_type))
}

fn parse_run_command_reply(bytes: &[u8], command: &str) -> Result<()> {
    let replies: Vec<Value> =
        serde_json::from_slice(bytes).context("Failed to parse Sway IPC run_command JSON reply")?;
    for reply in replies {
        let ok = reply
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !ok {
            let err_msg = reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("Sway command `{command}` failed: {err_msg}");
        }
    }
    Ok(())
}

fn parse_sway_con_id(window_id: &str) -> Result<u64> {
    let trimmed = window_id.trim();
    if trimmed.is_empty() {
        bail!("window_id must not be empty");
    }
    trimmed
        .parse::<u64>()
        .context("Invalid Sway window_id (expected numeric con_id)")
}

fn collect_sway_windows(node: &Value, workspace: &str, out: &mut Vec<WindowInfo>) {
    let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
    let current_ws = if node_type == "workspace" {
        node.get("name")
            .and_then(Value::as_str)
            .unwrap_or(workspace)
    } else {
        workspace
    };

    let nodes_empty = node
        .get("nodes")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let has_pid = node.get("pid").and_then(Value::as_i64).is_some();
    let has_app_id = node.get("app_id").is_some_and(|v| !v.is_null());
    let has_window = node.get("window").is_some_and(|v| !v.is_null());
    let is_leaf_window = matches!(node_type, "con" | "floating_con")
        && (has_pid || (nodes_empty && (has_app_id || has_window)));

    if is_leaf_window {
        let id = node
            .get("id")
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let class = node
            .get("app_id")
            .and_then(Value::as_str)
            .or_else(|| {
                node.get("window_properties")
                    .and_then(|p| p.get("class"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .to_string();
        let title = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let focused = node
            .get("focused")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pid = node.get("pid").and_then(Value::as_i64).map(|p| p as i32);

        if let Some(r) = node.get("rect") {
            let x = r.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
            let y = r.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
            let w = r.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
            let h = r.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
            out.push(WindowInfo {
                id,
                class,
                title,
                workspace: current_ws.to_string(),
                rect: Rect::new(x, y, w, h),
                focused,
                pid,
            });
        }
    }

    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                collect_sway_windows(child, current_ws, out);
            }
        }
    }
}

fn parse_sway_bounds(outputs_json: &[u8]) -> Result<Rect> {
    let outputs: Vec<Value> =
        serde_json::from_slice(outputs_json).context("Failed to parse swaymsg get_outputs JSON")?;
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut found = false;

    for out in outputs {
        if !out.get("active").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        if let Some(r) = out.get("rect") {
            found = true;
            let x = r.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
            let y = r.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
            let w = r.get("width").and_then(Value::as_i64).unwrap_or(0) as i32;
            let h = r.get("height").and_then(Value::as_i64).unwrap_or(0) as i32;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x.saturating_add(w));
            max_y = max_y.max(y.saturating_add(h));
        }
    }

    if !found {
        bail!("No active Sway outputs found");
    }
    Ok(Rect::new(
        min_x,
        min_y,
        u32::try_from(max_x.checked_sub(min_x).context("Sway width overflow")?)
            .context("Invalid Sway output width")?,
        u32::try_from(max_y.checked_sub(min_y).context("Sway height overflow")?)
            .context("Invalid Sway output height")?,
    ))
}

#[async_trait]
impl CompositorBackend for SwayBackend {
    fn name(&self) -> &'static str {
        "sway"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let bytes = self.query_ipc_json(IPC_GET_TREE, "get_tree").await?;
        let root: Value = serde_json::from_slice(&bytes).context("Failed to parse sway tree")?;
        let mut windows = Vec::new();
        collect_sway_windows(&root, "", &mut windows);
        Ok(windows)
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let id = parse_sway_con_id(window_id)?;
        let command = format!("[con_id={id}] focus");
        self.run_command(&command).await
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        self.capture_screen_scaled(region, None).await
    }

    async fn capture_screen_scaled(
        &self,
        region: Option<Rect>,
        scale_hint: Option<f64>,
    ) -> Result<RgbImage> {
        capture_with_grim(region, scale_hint).await
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        let bytes = self.query_ipc_json(IPC_GET_OUTPUTS, "get_outputs").await?;
        parse_sway_bounds(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[test]
    fn parses_sway_tree_including_xwayland_leaf_without_pid() {
        let tree: Value = serde_json::json!({
            "type": "root",
            "nodes": [{
                "type": "workspace",
                "name": "2",
                "nodes": [
                    {
                        "type": "con",
                        "id": 42,
                        "app_id": "firefox",
                        "name": "Docs",
                        "pid": 1234,
                        "focused": true,
                        "rect": { "x": 10, "y": 20, "width": 1200, "height": 800 }
                    },
                    {
                        "type": "con",
                        "id": 99,
                        "app_id": null,
                        "window": 12582915,
                        "window_properties": { "class": "XTerm" },
                        "name": "xterm",
                        "pid": null,
                        "focused": false,
                        "nodes": [],
                        "rect": { "x": 0, "y": 0, "width": 800, "height": 600 }
                    },
                    {
                        "type": "con",
                        "id": 100,
                        "app_id": null,
                        "window": null,
                        "pid": null,
                        "nodes": [],
                        "rect": { "x": 0, "y": 0, "width": 100, "height": 100 }
                    }
                ]
            }]
        });
        let mut windows = Vec::new();
        collect_sway_windows(&tree, "", &mut windows);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].id, "42");
        assert_eq!(windows[0].class, "firefox");
        assert_eq!(windows[0].workspace, "2");
        assert!(windows[0].focused);

        assert_eq!(windows[1].id, "99");
        assert_eq!(windows[1].class, "XTerm");
        assert_eq!(windows[1].pid, None);

        let outputs = br#"[{"active":true,"rect":{"x":0,"y":0,"width":1920,"height":1080}}]"#;
        assert_eq!(
            parse_sway_bounds(outputs).unwrap(),
            Rect::new(0, 0, 1920, 1080)
        );
    }

    #[test]
    fn strictly_validates_sway_con_id_against_injection() {
        assert_eq!(parse_sway_con_id("42").unwrap(), 42);
        assert_eq!(parse_sway_con_id("  12345 ").unwrap(), 12345);
        assert!(parse_sway_con_id("").is_err());
        assert!(parse_sway_con_id("-1").is_err());
        assert!(parse_sway_con_id("1] exec sh -c 'id'; [con_id=1").is_err());
        assert!(parse_sway_con_id("0x2a").is_err());
    }

    #[test]
    fn encodes_and_decodes_i3_ipc_frames() {
        let frame = encode_i3_ipc(IPC_RUN_COMMAND, b"[con_id=7] focus").unwrap();
        let header: [u8; IPC_HEADER_LEN] = frame[..IPC_HEADER_LEN].try_into().unwrap();
        let (len, msg_type) = decode_i3_ipc_header(&header).unwrap();
        assert_eq!(len as usize, b"[con_id=7] focus".len());
        assert_eq!(msg_type, IPC_RUN_COMMAND);
        assert_eq!(&frame[IPC_HEADER_LEN..], b"[con_id=7] focus");

        let bad_header = *b"badmag\x00\x00\x00\x00\x00\x00\x00\x00";
        assert!(decode_i3_ipc_header(&bad_header).is_err());
    }

    #[tokio::test]
    async fn communicates_directly_over_swaysock_i3_ipc() {
        let sock_path =
            std::env::temp_dir().join(format!("ldm-sway-ipc-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut hdr = [0u8; IPC_HEADER_LEN];
                stream.read_exact(&mut hdr).await.unwrap();
                let (len, msg_type) = decode_i3_ipc_header(&hdr).unwrap();
                let mut payload = vec![0u8; len as usize];
                stream.read_exact(&mut payload).await.unwrap();

                let reply_json = match msg_type {
                    IPC_GET_OUTPUTS => {
                        br#"[{"active":true,"rect":{"x":-1920,"y":0,"width":1920,"height":1080}}]"#
                            .as_slice()
                    }
                    IPC_RUN_COMMAND => {
                        assert_eq!(payload, b"[con_id=42] focus");
                        br#"[{"success":true}]"#.as_slice()
                    }
                    other => panic!("unexpected i3-ipc type {other}"),
                };
                let resp = encode_i3_ipc(msg_type, reply_json).unwrap();
                stream.write_all(&resp).await.unwrap();
            }
        });

        let backend = SwayBackend::with_socket_path(Some(sock_path.clone()));
        assert_eq!(
            backend.desktop_bounds().await.unwrap(),
            Rect::new(-1920, 0, 1920, 1080)
        );
        backend.focus_window("42").await.unwrap();

        server.await.unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }
}
