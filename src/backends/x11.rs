use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use image::{ImageFormat, RgbImage};
use tokio::process::Command;

use crate::backends::CompositorBackend;
use crate::backends::hyprland::decode_ppm_p6_to_rgb;
use crate::types::{Rect, WindowInfo};

const X11_TIMEOUT: Duration = Duration::from_secs(5);
static SCROT_SEQ: AtomicU64 = AtomicU64::new(1);

/// X11 / Headless Xvfb backend using `wmctrl`, `xdotool`, and `import` (or `scrot`).
#[derive(Debug, Default, Clone)]
pub struct X11Backend;

impl X11Backend {
    pub fn new() -> Self {
        Self
    }
}

struct PrivateTempFile {
    path: PathBuf,
}

impl PrivateTempFile {
    fn new() -> Result<Self> {
        let uid = std::fs::metadata("/proc/self")
            .map(|m| m.uid())
            .unwrap_or(u32::MAX);
        let base = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir).join("linux-desktop-mcp"),
            None => std::env::temp_dir().join(format!("linux-desktop-mcp-{uid}")),
        };
        if !base.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&base)
                .with_context(|| format!("Failed to create private temp dir {}", base.display()))?;
        }
        let meta = std::fs::symlink_metadata(&base)
            .with_context(|| format!("Failed to stat temp dir {}", base.display()))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            bail!("Refusing to use non-directory temp path {}", base.display());
        }
        if uid != u32::MAX && meta.uid() != uid {
            bail!(
                "Refusing to use temp directory {} owned by uid {}",
                base.display(),
                meta.uid()
            );
        }
        let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));

        let seq = SCROT_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("x11-{}-{seq}.png", std::process::id()));
        Ok(Self { path })
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn validate_x11_window_id(window_id: &str) -> Result<&str> {
    let trimmed = window_id.trim();
    if trimmed.is_empty() {
        bail!("window_id must not be empty");
    }
    let valid = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        !hex.is_empty() && hex.len() <= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        trimmed.len() <= 20 && trimmed.bytes().all(|b| b.is_ascii_digit())
    };
    if !valid {
        bail!("Invalid X11 window_id `{trimmed}` (expected hex 0x... or decimal window ID)");
    }
    Ok(trimmed)
}

fn is_x11_fullscreen(state: &str) -> bool {
    state.contains("_NET_WM_STATE_FULLSCREEN")
}

/// `xdotool` arguments for a new geometry, resize first.
fn x11_geometry_args(
    id: &str,
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
) -> Vec<Vec<String>> {
    let args = |verb: &str, a: String, b: String| {
        vec![verb.to_string(), "--".to_string(), id.to_string(), a, b]
    };
    let size = size.map(|(w, h)| args("windowsize", w.to_string(), h.to_string()));
    let pos = position.map(|(x, y)| args("windowmove", x.to_string(), y.to_string()));
    size.into_iter().chain(pos).collect()
}

fn clamp_x11_region(r: Rect) -> Result<(u32, u32, u32, u32)> {
    if !r.is_non_empty() {
        bail!("Capture region must have non-zero width and height");
    }
    let x0 = i64::from(r.x.max(0));
    let y0 = i64::from(r.y.max(0));
    let x1 = i64::from(r.x) + i64::from(r.width);
    let y1 = i64::from(r.y) + i64::from(r.height);
    if x1 <= x0 || y1 <= y0 {
        bail!("Capture region lies completely outside non-negative X11 screen coordinates");
    }
    Ok((x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

fn parse_wmctrl_lines(output: &str, active_id: Option<&str>) -> Vec<WindowInfo> {
    let mut windows = Vec::new();
    for line in output.lines() {
        // `wmctrl -lGpx`: <win_id> <ws> <pid> <x> <y> <w> <h> <wm_class> <host> [title...]
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 9 {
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

async fn run_cmd_with_timeout(cmd: &mut Command, label: &str) -> Result<std::process::Output> {
    cmd.kill_on_drop(true);
    tokio::time::timeout(X11_TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("Timed out executing `{label}`"))?
        .with_context(|| format!("Failed to execute `{label}`"))
}

#[async_trait]
impl CompositorBackend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let mut wmctrl_cmd = Command::new("wmctrl");
        wmctrl_cmd.args(["-lGpx"]);
        let mut xdotool_cmd = Command::new("xdotool");
        xdotool_cmd.args(["getactivewindow"]);

        let (wmctrl_res, active_res) = tokio::join!(
            run_cmd_with_timeout(&mut wmctrl_cmd, "wmctrl -lGpx"),
            run_cmd_with_timeout(&mut xdotool_cmd, "xdotool getactivewindow"),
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

    async fn set_window_geometry(
        &self,
        window_id: &str,
        position: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
    ) -> Result<Option<String>> {
        let id = validate_x11_window_id(window_id)?;
        // Without `xprop` the state is unknown: the window manager then decides.
        let mut xprop = Command::new("xprop");
        xprop.args(["-id", id, "_NET_WM_STATE"]);
        if let Ok(out) = run_cmd_with_timeout(&mut xprop, "xprop").await
            && is_x11_fullscreen(&String::from_utf8_lossy(&out.stdout))
        {
            bail!("The window is fullscreen: it was not changed");
        }
        for args in x11_geometry_args(id, position, size) {
            let mut cmd = Command::new("xdotool");
            cmd.args(&args);
            let out = run_cmd_with_timeout(&mut cmd, "xdotool")
                .await
                .context("Failed to execute `xdotool` (install `xdotool`)")?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                bail!("`xdotool {}` failed: {}", args.join(" "), stderr.trim());
            }
        }
        Ok(None)
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let trimmed = validate_x11_window_id(window_id)?;
        let mut cmd = Command::new("xdotool");
        cmd.args(["windowactivate", "--sync", "--", trimmed]);
        let output = run_cmd_with_timeout(&mut cmd, "xdotool windowactivate")
            .await
            .context("Failed to execute `xdotool windowactivate` (install `xdotool`)")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`xdotool windowactivate` failed: {}", stderr.trim());
        }
        Ok(())
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        let clamped = region.map(clamp_x11_region).transpose()?;

        // Prefer ImageMagick `import` writing uncompressed PPM to stdout (zero temp files,
        // zero zlib encode/decode overhead), falling back to `scrot` in a private 0700 dir.
        let mut import_cmd = Command::new("import");
        import_cmd.args(["-window", "root"]);
        if let Some((x, y, w, h)) = clamped {
            import_cmd.args(["-crop", &format!("{w}x{h}+{x}+{y}")]);
        }
        import_cmd.arg("ppm:-");

        if let Ok(output) = run_cmd_with_timeout(&mut import_cmd, "import").await
            && output.status.success()
        {
            let stdout = output.stdout;
            return tokio::task::spawn_blocking(move || decode_ppm_p6_to_rgb(stdout))
                .await
                .context("PPM decode task panicked")?;
        }

        let tmp = PrivateTempFile::new()?;
        let mut scrot = Command::new("scrot");
        scrot.arg("-o");
        if let Some((x, y, w, h)) = clamped {
            scrot.args(["-a", &format!("{x},{y},{w},{h}")]);
        }
        scrot.arg(&tmp.path);

        let out = run_cmd_with_timeout(&mut scrot, "scrot")
            .await
            .context("Failed to execute `scrot` or `import` for X11 screenshot")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("`scrot` failed: {}", stderr.trim());
        }

        let bytes = std::fs::read(&tmp.path).context("Failed reading temporary scrot PNG")?;
        drop(tmp);

        tokio::task::spawn_blocking(move || {
            let img = image::load_from_memory_with_format(&bytes, ImageFormat::Png)
                .context("Failed decoding PNG from `scrot`")?;
            Ok(img.to_rgb8())
        })
        .await
        .context("scrot PNG decode task panicked")?
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        let mut cmd = Command::new("xdotool");
        cmd.arg("getdisplaygeometry");
        let output = run_cmd_with_timeout(&mut cmd, "xdotool getdisplaygeometry").await?;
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

    async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        let mut cmd = Command::new("xdotool");
        cmd.args(["getmouselocation", "--shell"]);
        let output = run_cmd_with_timeout(&mut cmd, "xdotool getmouselocation").await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`xdotool getmouselocation` failed: {}", stderr.trim());
        }
        parse_mouse_location(&String::from_utf8_lossy(&output.stdout)).map(Some)
    }
}

/// Parse `xdotool getmouselocation --shell` output (`X=…\nY=…\nSCREEN=…\nWINDOW=…`).
fn parse_mouse_location(text: &str) -> Result<(i32, i32)> {
    let field = |key: &str| -> Result<i32> {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
            .with_context(|| format!("Missing {key} in xdotool getmouselocation output"))?
            .trim()
            .parse()
            .with_context(|| format!("Invalid {key} in xdotool getmouselocation output"))
    };
    Ok((field("X")?, field("Y")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wmctrl_output_including_untitled_windows() {
        let sample = "\
0x01e00003  0 1234   10   20   1280 720  firefox.Firefox arch My Title Here\n\
0x02000007  1 5678    0    0    640 480  xterm.XTerm arch\n";
        let wins = parse_wmctrl_lines(sample, Some("0x1e00003"));
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0].id, "0x01e00003");
        assert_eq!(wins[0].class, "firefox.Firefox");
        assert_eq!(wins[0].title, "My Title Here");
        assert_eq!(wins[0].rect, Rect::new(10, 20, 1280, 720));
        assert!(wins[0].focused);

        assert_eq!(wins[1].id, "0x02000007");
        assert_eq!(wins[1].class, "xterm.XTerm");
        assert_eq!(wins[1].title, "");
        assert!(!wins[1].focused);
    }

    #[test]
    fn parses_xdotool_mouse_location() {
        assert_eq!(
            parse_mouse_location("X=812\nY=440\nSCREEN=0\nWINDOW=123\n").unwrap(),
            (812, 440)
        );
        assert!(parse_mouse_location("Y=1\n").is_err());
        assert!(parse_mouse_location("X=a\nY=1\n").is_err());
    }

    #[test]
    fn builds_xdotool_geometry_commands() {
        let cmds = x11_geometry_args("0x1e00003", Some((-4, 8)), Some((640, 480)));
        assert_eq!(cmds[0], ["windowsize", "--", "0x1e00003", "640", "480"]);
        assert_eq!(cmds[1], ["windowmove", "--", "0x1e00003", "-4", "8"]);
        assert_eq!(x11_geometry_args("1", None, Some((64, 64))).len(), 1);
        assert!(is_x11_fullscreen(
            "_NET_WM_STATE(ATOM) = _NET_WM_STATE_FULLSCREEN"
        ));
        assert!(!is_x11_fullscreen("_NET_WM_STATE(ATOM) = "));
    }

    #[test]
    fn validates_x11_window_ids_strictly() {
        assert_eq!(validate_x11_window_id("0x01e00003").unwrap(), "0x01e00003");
        assert_eq!(validate_x11_window_id("123456").unwrap(), "123456");
        assert!(validate_x11_window_id("").is_err());
        assert!(validate_x11_window_id("--help").is_err());
        assert!(validate_x11_window_id("0x123; exec").is_err());
        assert!(validate_x11_window_id("0x").is_err());
    }

    #[test]
    fn clamps_negative_x11_regions() {
        assert_eq!(
            clamp_x11_region(Rect::new(-10, -20, 100, 80)).unwrap(),
            (0, 0, 90, 60)
        );
        assert!(clamp_x11_region(Rect::new(0, 0, 0, 10)).is_err());
        assert!(clamp_x11_region(Rect::new(-100, 0, 50, 50)).is_err());
    }

    #[test]
    fn private_temp_file_cleans_up_on_drop() {
        let tmp = PrivateTempFile::new().unwrap();
        let path = tmp.path.clone();
        std::fs::write(&path, b"test").unwrap();
        assert!(path.exists());
        drop(tmp);
        assert!(!path.exists());
    }
}
