use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use image::{ImageFormat, RgbaImage};
use tokio::process::Command;

use crate::backends::CompositorBackend;
use crate::types::{Rect, WindowInfo};

/// X11 / Headless Xvfb backend using `wmctrl`, `xdotool`, and `scrot` (or `import`).
#[derive(Debug, Default, Clone)]
pub struct X11Backend;

impl X11Backend {
    pub fn new() -> Self {
        Self
    }
}

fn parse_wmctrl_lines(output: &str, active_id: Option<&str>) -> Vec<WindowInfo> {
    let mut windows = Vec::new();
    for line in output.lines() {
        // `wmctrl -lGpx`: <win_id> <ws> <pid> <x> <y> <w> <h> <wm_class> <host> <title...>
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 10 {
            continue;
        }
        let id = parts[0].to_string();
        let workspace = parts[1].to_string();
        let pid = parts[2].parse::<i32>().ok().filter(|&p| p > 0);
        let Ok(x) = parts[3].parse::<i32>() else {
            continue;
        };
        let Ok(y) = parts[4].parse::<i32>() else {
            continue;
        };
        let Ok(w) = parts[5].parse::<u32>() else {
            continue;
        };
        let Ok(h) = parts[6].parse::<u32>() else {
            continue;
        };
        let class = parts[7].to_string();
        let title = parts[9..].join(" ");

        let focused = active_id.is_some_and(|act| {
            u64::from_str_radix(act.trim_start_matches("0x"), 16).ok()
                == u64::from_str_radix(id.trim_start_matches("0x"), 16).ok()
        });

        windows.push(WindowInfo {
            id,
            class,
            title,
            workspace,
            rect: Rect::new(x, y, w, h),
            focused,
            pid,
        });
    }
    windows
}

#[async_trait]
impl CompositorBackend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let (wmctrl_res, active_res) = tokio::join!(
            Command::new("wmctrl").args(["-lGpx"]).output(),
            Command::new("xdotool").args(["getactivewindow"]).output(),
        );

        let wmctrl = wmctrl_res.context("Failed to execute `wmctrl -lGpx` (install `wmctrl`)")?;
        if !wmctrl.status.success() {
            let stderr = String::from_utf8_lossy(&wmctrl.stderr);
            bail!("`wmctrl -lGpx` failed: {}", stderr.trim());
        }

        let active_hex = active_res.ok().and_then(|out| {
            if !out.status.success() {
                return None;
            }
            let dec: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
            Some(format!("0x{dec:x}"))
        });

        let stdout = String::from_utf8_lossy(&wmctrl.stdout);
        Ok(parse_wmctrl_lines(&stdout, active_hex.as_deref()))
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let trimmed = window_id.trim();
        if trimmed.is_empty() {
            bail!("window_id must not be empty");
        }
        let output = Command::new("xdotool")
            .args(["windowactivate", "--sync", trimmed])
            .output()
            .await
            .context("Failed to execute `xdotool windowactivate` (install `xdotool`)")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`xdotool windowactivate` failed: {}", stderr.trim());
        }
        Ok(())
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbaImage> {
        // Use ImageMagick `import` writing PNG to stdout (zero temp files) with `scrot` fallback.
        let mut import_cmd = Command::new("import");
        import_cmd.args(["-window", "root"]);
        if let Some(r) = region {
            import_cmd.args([
                "-crop",
                &format!("{}x{}+{}+{}", r.width, r.height, r.x, r.y),
            ]);
        }
        import_cmd.arg("png:-");

        if let Ok(output) = import_cmd.output().await
            && output.status.success()
        {
            let img = image::load_from_memory_with_format(&output.stdout, ImageFormat::Png)
                .context("Failed to decode PNG from `import`")?;
            return Ok(img.to_rgba8());
        }

        let tmp = std::env::temp_dir().join(format!("ldm-x11-{}.png", std::process::id()));
        let mut scrot = Command::new("scrot");
        scrot.arg("-o");
        if let Some(r) = region {
            scrot.args(["-a", &format!("{},{},{},{}", r.x, r.y, r.width, r.height)]);
        }
        scrot.arg(&tmp);

        let out = scrot
            .output()
            .await
            .context("Failed to execute `scrot` or `import` for X11 screenshot")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("`scrot` failed: {}", stderr.trim());
        }
        let bytes = std::fs::read(&tmp).context("Failed reading temporary scrot PNG")?;
        let _ = std::fs::remove_file(&tmp);
        let img = image::load_from_memory_with_format(&bytes, ImageFormat::Png)
            .context("Failed decoding PNG from `scrot`")?;
        Ok(img.to_rgba8())
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        let output = Command::new("xdotool")
            .arg("getdisplaygeometry")
            .output()
            .await
            .context("Failed to execute `xdotool getdisplaygeometry`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`xdotool getdisplaygeometry` failed: {}", stderr.trim());
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut parts = text.split_whitespace();
        let w: u32 = parts
            .next()
            .context("Missing width from xdotool")?
            .parse()
            .context("Invalid X11 width")?;
        let h: u32 = parts
            .next()
            .context("Missing height from xdotool")?
            .parse()
            .context("Invalid X11 height")?;
        Ok(Rect::new(0, 0, w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wmctrl_output() {
        let sample =
            "0x01e00003  0 1234   10   20   1280 720  firefox.Firefox arch My Title Here\n";
        let wins = parse_wmctrl_lines(sample, Some("0x1e00003"));
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id, "0x01e00003");
        assert_eq!(wins[0].class, "firefox.Firefox");
        assert_eq!(wins[0].title, "My Title Here");
        assert_eq!(wins[0].rect, Rect::new(10, 20, 1280, 720));
        assert!(wins[0].focused);
    }
}
