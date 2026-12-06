use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use image::RgbaImage;
use serde_json::Value;
use tokio::process::Command;

use crate::backends::CompositorBackend;
use crate::backends::hyprland::decode_ppm_p6_to_rgba;
use crate::types::{Rect, WindowInfo};

/// Sway / wlroots backend using `swaymsg` JSON IPC and `grim -t ppm -`.
#[derive(Debug, Default, Clone)]
pub struct SwayBackend;

impl SwayBackend {
    pub fn new() -> Self {
        Self
    }

    async fn swaymsg_json(&self, msg_type: &str) -> Result<Vec<u8>> {
        let output = Command::new("swaymsg")
            .args(["-t", msg_type, "--raw"])
            .output()
            .await
            .with_context(|| format!("Failed to execute `swaymsg -t {msg_type}`"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`swaymsg -t {msg_type}` failed: {}", stderr.trim());
        }
        Ok(output.stdout)
    }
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

    let is_leaf_window = matches!(node_type, "con" | "floating_con")
        && node.get("pid").and_then(Value::as_i64).is_some();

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
            max_x = max_x.max(x + w);
            max_y = max_y.max(y + h);
        }
    }

    if !found {
        bail!("No active Sway outputs found");
    }
    Ok(Rect::new(
        min_x,
        min_y,
        u32::try_from(max_x - min_x).context("Invalid Sway output width")?,
        u32::try_from(max_y - min_y).context("Invalid Sway output height")?,
    ))
}

#[async_trait]
impl CompositorBackend for SwayBackend {
    fn name(&self) -> &'static str {
        "sway"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let bytes = self.swaymsg_json("get_tree").await?;
        let root: Value = serde_json::from_slice(&bytes).context("Failed to parse sway tree")?;
        let mut windows = Vec::new();
        collect_sway_windows(&root, "", &mut windows);
        Ok(windows)
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let trimmed = window_id.trim();
        if trimmed.is_empty() {
            bail!("window_id must not be empty");
        }
        let selector = format!("[con_id={trimmed}] focus");
        let output = Command::new("swaymsg")
            .arg(&selector)
            .output()
            .await
            .context("Failed to execute `swaymsg` focus")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`swaymsg {selector}` failed: {}", stderr.trim());
        }
        Ok(())
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbaImage> {
        let mut cmd = Command::new("grim");
        if let Some(rect) = region {
            if !rect.is_non_empty() {
                bail!("Capture region must have non-zero width and height");
            }
            cmd.args(["-g", &rect.to_grim_geometry()]);
        }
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
        let bytes = self.swaymsg_json("get_outputs").await?;
        parse_sway_bounds(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sway_tree_and_outputs() {
        let tree: Value = serde_json::json!({
            "type": "root",
            "nodes": [{
                "type": "workspace",
                "name": "2",
                "nodes": [{
                    "type": "con",
                    "id": 42,
                    "app_id": "firefox",
                    "name": "Docs",
                    "pid": 1234,
                    "focused": true,
                    "rect": { "x": 10, "y": 20, "width": 1200, "height": 800 }
                }]
            }]
        });
        let mut windows = Vec::new();
        collect_sway_windows(&tree, "", &mut windows);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "42");
        assert_eq!(windows[0].class, "firefox");
        assert_eq!(windows[0].workspace, "2");
        assert!(windows[0].focused);

        let outputs = br#"[{"active":true,"rect":{"x":0,"y":0,"width":1920,"height":1080}}]"#;
        assert_eq!(
            parse_sway_bounds(outputs).unwrap(),
            Rect::new(0, 0, 1920, 1080)
        );
    }
}
