pub mod tools;

use std::fmt::Write as _;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType as ResizeFilter;
use image::{ImageEncoder, RgbaImage};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::a11y::element_map::{
    DEFAULT_MAX_TOKENS, ElementMap, IdRegistry, Line, SnapMode, ViewOpts, render_snapshot,
};
use crate::a11y::{A11yClient, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ELEMENTS};
use crate::activity::{self, ActivityTracker};
use crate::backends::{CompositorBackend, detect_backend};
use crate::input::MouseButton;
use crate::input::clipboard;
use crate::input::uinput::{UinputDriver, is_direct_typeable};
use crate::types::{Rect, WindowInfo};
use crate::vision::som;

const PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_MAX_WIDTH: u32 = 1280;
const DEFAULT_JPEG_QUALITY: u8 = 80;

/// Real/effective uid of this process without `libc` (owner of `/proc/self`).
fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// Per-user private fallback directory used when `XDG_RUNTIME_DIR` is unset.
fn fallback_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/linux-desktop-mcp-{}", current_uid()))
}

/// Default UNIX socket path for daemon-backed CLI mode (`$XDG_RUNTIME_DIR/linux-desktop-mcp.sock`,
/// else `/tmp/linux-desktop-mcp-<uid>/linux-desktop-mcp.sock` inside a 0700 per-user directory).
pub fn default_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir).join("linux-desktop-mcp.sock"),
        None => fallback_socket_dir().join("linux-desktop-mcp.sock"),
    }
}

/// Create `dir` with mode 0700 if missing. When `strict`, an existing directory must be a real
/// directory owned by us with mode 0700, otherwise it is refused (guards against `/tmp` squatting).
fn prepare_socket_dir(dir: &Path, strict: bool) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if strict {
                let mode = meta.permissions().mode() & 0o777;
                if !meta.file_type().is_dir() || meta.uid() != current_uid() || mode != 0o700 {
                    bail!(
                        "Refusing to use socket directory {}: it must be a directory owned by uid {} with mode 0700",
                        dir.display(),
                        current_uid()
                    );
                }
            }
            Ok(())
        }
        Err(_) => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("Failed to create socket directory {}", dir.display())),
    }
}

/// Remove a stale socket at `path`; never deletes anything that is not a socket.
fn remove_stale_socket(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(path);
        } else {
            bail!(
                "{} exists and is not a socket; refusing to remove it",
                path.display()
            );
        }
    }
    Ok(())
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

const MAX_BATCH_ACTIONS: usize = 20;
const DEFAULT_SETTLE_MS: u64 = 150;

/// Tools that change desktop state and therefore observe afterwards.
fn is_mutating_tool(name: &str) -> bool {
    activity::is_mutating_tool(name)
}

fn settle_ms(args: &Value) -> u64 {
    args.get("settle_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SETTLE_MS)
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
            "Input blocked: no focused window (allowed workspaces: {})",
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
    let matched = windows_for_selector(windows, spec);
    if matched.is_empty() {
        return Some(format!(
            "Focus blocked: no window matches `{spec}` (allowed workspaces: {})",
            allowed_list(allowed)
        ));
    }
    matched
        .iter()
        .find(|w| !allowed.contains(&w.workspace))
        .map(|w| {
            format!(
                "Focus blocked: window {} is on workspace {} (allowed: {})",
                w.class,
                w.workspace,
                allowed_list(allowed)
            )
        })
}

const DEFAULT_STEP_DELAY_MS: u64 = 60;

/// Pause between `desktop_batch` actions so slow toolkits (Swing) can process each one.
fn step_delay_ms(args: &Value) -> u64 {
    args.get("step_delay_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_STEP_DELAY_MS)
        .min(2000)
}

/// Append `extra` to the first text block of `content`.
fn append_text(content: &mut Vec<Value>, extra: &str) {
    if let Some(Value::String(t)) = content.first_mut().and_then(|c| c.get_mut("text")) {
        t.push('\n');
        t.push_str(extra);
    } else {
        content.push(json!({ "type": "text", "text": extra }));
    }
}

/// What the previous snapshot printed, used for diff snapshots.
struct PrevView {
    window_key: String,
    view_key: String,
    /// Effective modal/root scope of that view (`View::scope_note`), empty when unscoped.
    scope_key: String,
    lines: Vec<Line>,
}

/// Baseline lines for a diff and whether the effective scope changed since the last snapshot
/// (a scope change, e.g. a modal closing, must print a full view instead of a giant diff).
fn diff_baseline<'a>(
    prev: Option<&'a PrevView>,
    window_key: &str,
    view_key: &str,
    scope_key: &str,
) -> (Option<&'a [Line]>, bool) {
    let Some(p) = prev.filter(|p| p.window_key == window_key && p.view_key == view_key) else {
        return (None, false);
    };
    if p.scope_key != scope_key {
        return (None, true);
    }
    (Some(p.lines.as_slice()), false)
}

/// Stateful MCP server holding persistent compositor, AT-SPI2, `/dev/uinput`,
/// and ephemeral element-cache handles across tool calls.
pub struct McpServer {
    backend: Box<dyn CompositorBackend>,
    a11y: Option<A11yClient>,
    uinput: Option<UinputDriver>,
    cached_bounds: Option<Rect>,
    elements: ElementMap,
    ids: IdRegistry,
    window_key: Option<String>,
    prev_view: Option<PrevView>,
    last_window_arg: Option<String>,
    last_shot: Option<ShotTransform>,
    read_only: bool,
    /// When non-empty, mutating tools only run while the focused window is on one of these
    /// workspaces (and `desktop_focus` may only target windows on them).
    allowed_workspaces: Vec<String>,
    activity: ActivityTracker,
}

impl McpServer {
    pub fn new(read_only: bool) -> Result<Self> {
        let backend = detect_backend()?;
        Ok(Self::with_backend(backend, read_only))
    }

    /// Build a server that only consults the STOP file (no state publishing, no overlay).
    /// Use [`McpServer::enable_activity`] to publish activity for the border overlay.
    pub fn with_backend(backend: Box<dyn CompositorBackend>, read_only: bool) -> Self {
        Self::with_state_dir(backend, read_only, activity::state_dir())
    }

    pub fn with_state_dir(
        backend: Box<dyn CompositorBackend>,
        read_only: bool,
        state_dir: PathBuf,
    ) -> Self {
        Self {
            backend,
            a11y: None,
            uinput: None,
            cached_bounds: None,
            elements: ElementMap::default(),
            ids: IdRegistry::default(),
            window_key: None,
            prev_view: None,
            last_window_arg: None,
            last_shot: None,
            read_only,
            allowed_workspaces: Vec::new(),
            activity: ActivityTracker::new(state_dir, read_only, false, false),
        }
    }

    /// Restrict input to windows on these workspaces (`serve --allow-workspace`). Empty = off.
    pub fn set_allowed_workspaces(&mut self, workspaces: Vec<String>) {
        self.allowed_workspaces = workspaces
            .into_iter()
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
            .collect();
    }

    /// Publish `state-<pid>.json` so the overlay / `status` can see this process, optionally
    /// auto-spawning the border overlay on first activity. Call inside the tokio runtime.
    pub fn enable_activity(&mut self, spawn_overlay: bool) {
        let dir = self.activity.dir().to_path_buf();
        self.activity = ActivityTracker::new(dir, self.read_only, true, spawn_overlay);
    }

    /// Remove this process's activity state file (clean shutdown).
    pub fn shutdown(&self) {
        self.activity.shutdown();
    }

    /// Run the newline-delimited JSON-RPC 2.0 MCP server over `stdin`/`stdout`.
    /// All diagnostic logs go to `stderr` to keep `stdout` strictly valid JSON-RPC.
    pub async fn run_stdio(&mut self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut lines = BufReader::new(stdin).lines();

        while let Some(line) = lines
            .next_line()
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
                    write_json_line(&mut stdout, &resp).await?;
                    continue;
                }
            };

            if let Some(resp) = self.handle_request(req).await {
                write_json_line(&mut stdout, &resp).await?;
            }
        }

        Ok(())
    }

    /// Run the same warm `McpServer` over a local UNIX domain socket so CLI invocations
    /// share persistent Hyprland, AT-SPI2, `/dev/uinput`, and `ElementMap` state (< 1 ms RTT).
    pub async fn run_unix_socket(&mut self, socket_path: &Path) -> Result<()> {
        if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            prepare_socket_dir(parent, parent == fallback_socket_dir())?;
        }
        remove_stale_socket(socket_path)?;

        let listener = UnixListener::bind(socket_path)
            .with_context(|| format!("Failed to bind UNIX socket at {}", socket_path.display()))?;
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to chmod 0600 {}", socket_path.display()))?;
        eprintln!(
            "linux-desktop-mcp daemon listening on {} (backend={}, read_only={})",
            socket_path.display(),
            self.backend.name(),
            self.read_only
        );

        loop {
            let (stream, _) = listener
                .accept()
                .await
                .context("Failed accepting UNIX socket client")?;
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let req: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(err) => {
                        let resp =
                            json_rpc_error(Value::Null, -32700, &format!("Parse error: {err}"));
                        let _ = write_json_line(&mut writer, &resp).await;
                        continue;
                    }
                };
                if let Some(resp) = self.handle_request(req).await
                    && write_json_line(&mut writer, &resp).await.is_err()
                {
                    break;
                }
            }
        }
    }

    /// Process a single JSON-RPC 2.0 request or notification.
    /// Returns `None` for notifications (messages without an `id`).
    pub async fn handle_request(&mut self, req: Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        // Notifications have no `id` and must not receive a response.
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap();

        let resp = match method {
            "initialize" => json_rpc_ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "linux-desktop-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => json_rpc_ok(id, json!({})),
            "tools/list" => json_rpc_ok(id, json!({ "tools": tools::tool_definitions() })),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                match self.dispatch_tool(name, &args).await {
                    Ok(content) => json_rpc_ok(id, json!({ "content": content })),
                    Err(err) => json_rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": format!("error: {err:#}") }],
                            "isError": true
                        }),
                    ),
                }
            }
            other => json_rpc_error(id, -32601, &format!("Method not found: {other}")),
        };

        Some(resp)
    }

    async fn dispatch_tool(&mut self, name: &str, args: &Value) -> Result<Vec<Value>> {
        let Some(kind) = activity::classify_tool(name, args) else {
            return self.dispatch_inner(name, args).await;
        };
        let target = if self.activity.publishing() {
            self.activity_target(args).await
        } else {
            String::new()
        };
        self.activity.begin(kind, &target);
        let result = self.dispatch_inner(name, args).await;
        self.activity.end();
        result
    }

    /// Best-effort label for what the agent is acting on: the `window_id` argument if given,
    /// else the class of the focused window.
    async fn activity_target(&self, args: &Value) -> String {
        let spec = args.get("window_id").and_then(Value::as_str);
        match self.backend.list_windows().await {
            Ok(ws) => target_label(&ws, spec),
            Err(_) => spec.unwrap_or_default().to_string(),
        }
    }

    async fn dispatch_inner(&mut self, name: &str, args: &Value) -> Result<Vec<Value>> {
        if name == "desktop_batch" {
            return self.tool_batch(args).await;
        }
        let mut content = self.exec_tool(name, args).await?;
        if is_mutating_tool(name) {
            let mode = args
                .get("observe")
                .and_then(Value::as_str)
                .unwrap_or("diff");
            if mode != "none" {
                let extra = match self.observe(mode, settle_ms(args)).await {
                    Ok(text) => text,
                    Err(err) => format!("observe failed: {err:#}"),
                };
                append_text(&mut content, &extra);
            }
        }
        Ok(content)
    }

    /// Run one tool without any post-action observation.
    async fn exec_tool(&mut self, name: &str, args: &Value) -> Result<Vec<Value>> {
        if is_mutating_tool(name) && !self.allowed_workspaces.is_empty() {
            self.require_writable(name)?;
            self.check_workspace(name, args).await?;
        }
        match name {
            "desktop_list_windows" => self.tool_list_windows().await,
            "desktop_snapshot" => self.tool_snapshot(args).await,
            "desktop_get_text" => self.tool_get_text(args).await,
            "desktop_wait" => self.tool_wait(args).await,
            "desktop_focus" => {
                self.require_writable(name)?;
                self.tool_focus(args).await
            }
            "desktop_press" => {
                self.require_writable(name)?;
                self.tool_press(args).await
            }
            "desktop_double_click" => {
                self.require_writable(name)?;
                self.tool_double_click(args).await
            }
            "desktop_long_press" => {
                self.require_writable(name)?;
                self.tool_long_press(args).await
            }
            "desktop_drag" => {
                self.require_writable(name)?;
                self.tool_drag(args).await
            }
            "desktop_scroll" => {
                self.require_writable(name)?;
                self.tool_scroll(args).await
            }
            "desktop_type" => {
                self.require_writable(name)?;
                self.tool_type(args).await
            }
            "desktop_hotkey" => {
                self.require_writable(name)?;
                self.tool_hotkey(args).await
            }
            "desktop_batch" => bail!("desktop_batch cannot be nested"),
            other => bail!("Unknown tool: `{other}`"),
        }
    }

    /// Sleep `settle_ms`, then snapshot the last-used target window (no screenshot) in `mode`
    /// (`diff` or `full`) and return the text.
    async fn observe(&mut self, mode: &str, settle: u64) -> Result<String> {
        if settle > 0 {
            tokio::time::sleep(Duration::from_millis(settle)).await;
        }
        let mut args = json!({ "mode": if mode == "full" { "full" } else { "diff" } });
        if let Some(w) = &self.last_window_arg {
            args["window_id"] = json!(w);
        }
        let content = self.tool_snapshot(&args).await?;
        Ok(content
            .first()
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    async fn tool_batch(&mut self, args: &Value) -> Result<Vec<Value>> {
        let actions = args
            .get("actions")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Missing required array `actions`"))?;
        if actions.is_empty() || actions.len() > MAX_BATCH_ACTIONS {
            bail!("`actions` must contain 1-{MAX_BATCH_ACTIONS} entries");
        }
        let mode = args
            .get("observe")
            .and_then(Value::as_str)
            .unwrap_or("diff")
            .to_string();
        let step_delay = step_delay_ms(args);
        let mut report = String::new();
        let mut failure: Option<String> = None;
        for (i, action) in actions.iter().enumerate() {
            if i > 0 && step_delay > 0 {
                tokio::time::sleep(Duration::from_millis(step_delay)).await;
            }
            let tool = action.get("tool").and_then(Value::as_str).unwrap_or("");
            let mut a = action.get("args").cloned().unwrap_or_else(|| json!({}));
            if let Some(obj) = a.as_object_mut() {
                obj.insert("observe".into(), json!("none"));
            }
            match self.exec_tool(tool, &a).await {
                Ok(content) => {
                    let line = content
                        .first()
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("ok");
                    let line = line.lines().next().unwrap_or("ok");
                    let _ = writeln!(report, "{}. {tool}: {line}", i + 1);
                }
                Err(err) => {
                    failure = Some(format!(
                        "batch stopped at action {} (`{tool}`): {err:#} ({i} earlier actions ran)",
                        i + 1
                    ));
                    break;
                }
            }
        }
        if mode != "none" {
            let extra = match self.observe(&mode, settle_ms(args)).await {
                Ok(text) => text,
                Err(err) => format!("observe failed: {err:#}"),
            };
            let _ = write!(report, "{extra}");
        }
        match failure {
            Some(msg) => bail!("{msg}\n{report}"),
            None => Ok(vec![json!({ "type": "text", "text": report })]),
        }
    }

    /// Enforce `--allow-workspace`: input needs the focused window on an allowed workspace;
    /// `desktop_focus` needs every window its selector matches on an allowed workspace.
    async fn check_workspace(&self, tool: &str, args: &Value) -> Result<()> {
        let windows = self.backend.list_windows().await?;
        let reason = if tool == "desktop_focus" {
            let spec = args.get("window_id").and_then(Value::as_str).unwrap_or("");
            focus_block_reason(&self.allowed_workspaces, &windows, spec)
        } else {
            input_block_reason(&self.allowed_workspaces, &windows)
        };
        match reason {
            Some(r) => bail!("{r}"),
            None => Ok(()),
        }
    }

    fn require_writable(&self, tool: &str) -> Result<()> {
        if self.read_only {
            bail!("Tool `{tool}` is blocked because server is running in --read-only mode");
        }
        self.activity.check_stop()?;
        Ok(())
    }

    async fn ensure_a11y(&mut self) -> Result<A11yClient> {
        if let Some(client) = &self.a11y {
            return Ok(client.clone());
        }
        let client = A11yClient::connect().await?;
        self.a11y = Some(client.clone());
        Ok(client)
    }

    async fn ensure_uinput(&mut self) -> Result<&mut UinputDriver> {
        if self.uinput.is_none() {
            let bounds = match self.cached_bounds {
                Some(b) => b,
                None => {
                    let b = self.backend.desktop_bounds().await?;
                    self.cached_bounds = Some(b);
                    b
                }
            };
            let mut driver = UinputDriver::new(bounds).await?;
            driver.set_stop_dir(self.activity.dir().to_path_buf());
            self.uinput = Some(driver);
        }
        Ok(self.uinput.as_mut().unwrap())
    }

    fn resolve_target(
        &self,
        args: &Value,
        id_key: &str,
        x_key: &str,
        y_key: &str,
    ) -> Result<(i32, i32)> {
        if let Some(el_id) = args.get(id_key).and_then(Value::as_str) {
            let el = self.elements.get(el_id).ok_or_else(|| {
                anyhow!("Unknown or stale element_id `{el_id}` (run `desktop_snapshot` first)")
            })?;
            return Ok(el.rect.center());
        }
        let x = args.get(x_key).and_then(Value::as_i64).ok_or_else(|| {
            anyhow!("Provide either `{id_key}` or integer `{x_key}` and `{y_key}`")
        })?;
        let y = args.get(y_key).and_then(Value::as_i64).ok_or_else(|| {
            anyhow!("Provide either `{id_key}` or integer `{x_key}` and `{y_key}`")
        })?;
        match args.get("coord_space").and_then(Value::as_str) {
            None | Some("screen") => Ok((x as i32, y as i32)),
            Some("screenshot") => {
                let shot = self.last_shot.as_ref().ok_or_else(|| {
                    anyhow!(
                        "coord_space=\"screenshot\" requires a prior `desktop_snapshot` with include_screenshot=true"
                    )
                })?;
                Ok(shot.to_screen(x, y))
            }
            Some(other) => {
                bail!("Invalid coord_space `{other}` (use \"screen\" or \"screenshot\")")
            }
        }
    }

    async fn tool_list_windows(&self) -> Result<Vec<Value>> {
        let windows = self.backend.list_windows().await?;
        let text = serde_json::to_string_pretty(&windows)?;
        Ok(vec![json!({ "type": "text", "text": text })])
    }

    async fn tool_focus(&mut self, args: &Value) -> Result<Vec<Value>> {
        let window_id = args
            .get("window_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing required string `window_id`"))?;
        self.backend.focus_window(window_id).await?;
        // Invalidate cached element coordinates so stale IDs from the previous window can't fire.
        self.elements = ElementMap::default();
        self.ids.reset();
        self.window_key = None;
        self.prev_view = None;
        self.last_window_arg = None;
        self.last_shot = None;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Focused window {window_id}")
        })])
    }

    async fn tool_snapshot(&mut self, args: &Value) -> Result<Vec<Value>> {
        let window_arg = args.get("window_id").and_then(Value::as_str);
        self.last_window_arg = window_arg.map(str::to_string);
        let include_screenshot = args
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
            .map(|v| (v as u32).min(3840))
            .unwrap_or(DEFAULT_MAX_WIDTH);
        let format = args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("jpeg")
            .to_ascii_lowercase();
        // `format` historically selects the screenshot encoding; `text_format` picks the element
        // list style (`format: "verbose"` is accepted as an alias).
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
            .map(|v| (v as usize).clamp(1, 500))
            .unwrap_or(DEFAULT_MAX_ELEMENTS);

        // Fetch windows and refresh desktop bounds concurrently (~0.10 ms); if monitor layout
        // changed (hot-plug/rescale), drop the cached uinput driver so it re-registers cleanly.
        let (windows_res, bounds_res) =
            tokio::join!(self.backend.list_windows(), self.backend.desktop_bounds());
        let windows = windows_res?;
        if let Ok(new_bounds) = bounds_res {
            if self.cached_bounds.is_some_and(|old| old != new_bounds) {
                self.uinput = None;
            }
            self.cached_bounds = Some(new_bounds);
        }

        let target_window = match window_arg {
            Some("all") => None,
            Some(spec) => {
                let lower = spec.to_ascii_lowercase();
                let found = windows.iter().find(|w| {
                    w.id == spec
                        || w.class.to_ascii_lowercase().contains(&lower)
                        || w.title.to_ascii_lowercase().contains(&lower)
                });
                if found.is_none() {
                    bail!("No mapped window matched `{spec}`");
                }
                found.cloned()
            }
            None => windows.iter().find(|w| w.focused).cloned(),
        };

        let t0 = Instant::now();
        // Self-healing AT-SPI2 walk: if cached D-Bus connection fails, reconnect once and retry.
        let snap = match self.ensure_a11y().await {
            Ok(a11y) => match a11y
                .snapshot_window(target_window.as_ref(), max_elements, DEFAULT_MAX_DEPTH)
                .await
            {
                Ok(s) => s,
                Err(_) => {
                    self.a11y = None;
                    let a11y = self.ensure_a11y().await?;
                    a11y.snapshot_window(target_window.as_ref(), max_elements, DEFAULT_MAX_DEPTH)
                        .await?
                }
            },
            Err(err) => return Err(err),
        };
        let walk_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Stable IDs: keep the registry while we stay on the same target, reset on a window change.
        let key = target_window
            .as_ref()
            .map_or_else(|| "all".to_string(), |w| w.id.clone());
        if self.window_key.as_deref() != Some(key.as_str()) {
            self.ids.reset();
            self.window_key = Some(key);
        }
        let mut elements = snap.elements;
        self.ids.assign(&mut elements);
        self.elements = elements;
        let win_desc = match &target_window {
            Some(w) => format!(
                "[{}] {} ({}, rect={},{} {}x{})",
                w.class, w.title, w.id, w.rect.x, w.rect.y, w.rect.width, w.rect.height
            ),
            None => "all registered apps".to_string(),
        };

        let mut screenshot_note = String::new();
        let mut image_block = None;

        if include_screenshot {
            let capture_region = target_window.as_ref().map(|w| w.rect);
            let img = self.backend.capture_screen(capture_region).await?;
            let (orig_w, orig_h) = img.dimensions();
            // Logical size of the captured region: window rect, or the whole desktop. grim
            // captures physical pixels, so orig_w may be a multiple of the logical width (HiDPI).
            let logical = capture_region
                .or(self.cached_bounds)
                .unwrap_or_else(|| Rect::new(0, 0, orig_w, orig_h));
            let (out_w, out_h) = resized_dims(orig_w, orig_h, max_width);
            let transform = shot_transform(logical, out_w, out_h);
            let (sx, sy) = transform.image_px_per_logical();
            let (off_x, off_y) = (transform.origin_x, transform.origin_y);
            self.last_shot = Some(transform);
            let elements_for_som = if annotate_som {
                self.elements.elements().to_vec()
            } else {
                Vec::new()
            };
            let use_png = format == "png";

            // Run downscaling, SoM annotation, JPEG/PNG encoding, and base64 off the Tokio reactor.
            let encoded =
                tokio::task::spawn_blocking(move || -> Result<(String, &'static str, u32, u32)> {
                    let mut img = if (out_w, out_h) != (orig_w, orig_h) {
                        image::imageops::resize(&img, out_w, out_h, ResizeFilter::Triangle)
                    } else {
                        img
                    };

                    if !elements_for_som.is_empty() {
                        som::annotate_in_place_transformed(
                            &mut img,
                            &elements_for_som,
                            off_x,
                            off_y,
                            sx,
                            sy,
                        );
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
                .context("Screenshot encode task panicked")??;

            let (b64, mime, out_w, out_h) = encoded;
            screenshot_note = format!(
                " | screenshot={orig_w}x{orig_h}->{out_w}x{out_h} ({mime}, {:.1} KB b64)",
                (b64.len() as f64) / 1024.0
            );
            image_block = Some(json!({
                "type": "image",
                "data": b64,
                "mimeType": mime
            }));
        }

        let coords_note = match (&self.last_shot, image_block.is_some()) {
            (Some(t), true) => format!(
                "\ncoords: screenshot px -> screen = (X0 + x*Sx, Y0 + y*Sy), X0={} Y0={} Sx={:.4} Sy={:.4} (pass coord_space=\"screenshot\" to press/drag/scroll)",
                t.origin_x, t.origin_y, t.logical_per_px_x, t.logical_per_px_y
            ),
            _ => String::new(),
        };
        let header = format!(
            "Window: {win_desc}\nAT-SPI2: app={} visited={} elements={} walk={walk_ms:.1}ms{screenshot_note}{coords_note}\n\n",
            snap.matched_app.as_deref().unwrap_or("(none)"),
            snap.visited_nodes,
            self.elements.len(),
        );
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
        let view = self.elements.view(&opts)?;
        let omitted = view.omitted;
        let lines = view.lines;
        let window_key = self.window_key.clone().unwrap_or_default();
        let view_key = format!("{opts:?}");
        let scope_key = view.scope_note.clone().unwrap_or_default();
        let (baseline, scope_changed) =
            diff_baseline(self.prev_view.as_ref(), &window_key, &view_key, &scope_key);
        let mut list = render_snapshot(mode, baseline, &lines, verbose);
        if scope_changed {
            list.insert_str(0, "(scope changed: full view)\n");
        }
        self.prev_view = Some(PrevView {
            window_key,
            view_key,
            scope_key,
            lines,
        });
        let more = if omitted > 0 {
            format!("… {omitted} more (raise max_tokens, or use root/filter)\n")
        } else {
            String::new()
        };
        let scope_line = view
            .scope_note
            .map(|n| format!("({n})\n"))
            .unwrap_or_default();
        let body = format!("{header}{scope_line}{list}{more}");

        let mut content = vec![json!({ "type": "text", "text": body })];
        if let Some(img_val) = image_block {
            content.push(img_val);
        }

        Ok(content)
    }

    async fn tool_press(&mut self, args: &Value) -> Result<Vec<Value>> {
        let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
        let button = parse_button(args)?;
        self.ensure_uinput().await?.press(x, y, button).await?;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Clicked {:?} at ({x}, {y})", button)
        })])
    }

    async fn tool_double_click(&mut self, args: &Value) -> Result<Vec<Value>> {
        let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
        let button = parse_button(args)?;
        self.ensure_uinput()
            .await?
            .double_click(x, y, button)
            .await?;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Double-clicked {:?} at ({x}, {y})", button)
        })])
    }

    async fn tool_long_press(&mut self, args: &Value) -> Result<Vec<Value>> {
        let (x, y) = self.resolve_target(args, "element_id", "x", "y")?;
        let button = parse_button(args)?;
        let duration_ms = args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(600)
            .clamp(50, 10_000);
        self.ensure_uinput()
            .await?
            .long_press(x, y, button, duration_ms)
            .await?;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Long-pressed {:?} at ({x}, {y}) for {duration_ms}ms", button)
        })])
    }

    async fn tool_drag(&mut self, args: &Value) -> Result<Vec<Value>> {
        let (x1, y1) = self.resolve_target(args, "from_id", "x1", "y1")?;
        let (x2, y2) = self.resolve_target(args, "to_id", "x2", "y2")?;
        let steps = args
            .get("steps")
            .and_then(Value::as_u64)
            .unwrap_or(15)
            .clamp(1, 200) as u32;
        self.ensure_uinput()
            .await?
            .drag(x1, y1, x2, y2, steps)
            .await?;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Dragged from ({x1}, {y1}) to ({x2}, {y2}) in {steps} steps")
        })])
    }

    async fn tool_scroll(&mut self, args: &Value) -> Result<Vec<Value>> {
        let pos = if args.get("element_id").is_some()
            || args.get("x").is_some()
            || args.get("y").is_some()
        {
            Some(self.resolve_target(args, "element_id", "x", "y")?)
        } else {
            None
        };
        let dx = args.get("dx").and_then(Value::as_i64).unwrap_or(0) as i32;
        let dy = args.get("dy").and_then(Value::as_i64).unwrap_or(-3) as i32;
        self.ensure_uinput().await?.scroll(pos, dx, dy).await?;
        Ok(vec![json!({
            "type": "text",
            "text": format!("Scrolled dx={dx} dy={dy} at {:?}", pos)
        })])
    }

    async fn tool_type(&mut self, args: &Value) -> Result<Vec<Value>> {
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

        let use_clipboard = force_clipboard || !is_direct_typeable(text);
        if use_clipboard {
            let focused_class = match self.backend.list_windows().await {
                Ok(ws) => ws.into_iter().find(|w| w.focused).map(|w| w.class),
                Err(_) => None,
            };
            let keys = paste_keys_for(focused_class.as_deref(), paste_override);
            let previous = if restore_clipboard {
                clipboard::read_text().await
            } else {
                None
            };
            clipboard::copy_text(text).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.ensure_uinput().await?.hotkey(&keys).await?;
            if let Some(prev) = previous {
                // Give the target app time to read the selection before we replace it.
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Err(err) = clipboard::copy_text(&prev).await {
                    eprintln!("linux-desktop-mcp: failed to restore clipboard: {err:#}");
                }
            }
            Ok(vec![json!({
                "type": "text",
                "text": format!("Pasted {} bytes via clipboard + {}", text.len(), keys.join("+"))
            })])
        } else {
            self.ensure_uinput().await?.type_ascii(text, 3).await?;
            Ok(vec![json!({
                "type": "text",
                "text": format!("Typed {} ASCII chars via /dev/uinput", text.chars().count())
            })])
        }
    }

    async fn tool_hotkey(&mut self, args: &Value) -> Result<Vec<Value>> {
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

        self.ensure_uinput().await?.hotkey(&keys).await?;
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
            .map_or(2000, |v| (v as usize).clamp(1, 100_000));
        let el = self.elements.get(id).ok_or_else(|| {
            anyhow!("Unknown or stale element_id `{id}` (run `desktop_snapshot` first)")
        })?;
        let (bus, path) = (el.bus.clone(), el.path.clone());
        let a11y = self.ensure_a11y().await?;
        let text = a11y.element_text(&bus, &path, max_chars).await?;
        Ok(vec![
            json!({ "type": "text", "text": text.format(max_chars) }),
        ])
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

/// Send a single JSON-RPC tool call to a running `serve --socket` daemon.
pub async fn call_unix_socket(socket_path: &Path, tool_name: &str, args: Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket_path).await.with_context(|| {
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

    let mut lines = BufReader::new(stream).lines();
    let line = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow!("Daemon closed connection without replying"))?;
    let resp: Value =
        serde_json::from_str(&line).context("Invalid JSON-RPC response from daemon")?;
    Ok(resp)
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

fn parse_button(args: &Value) -> Result<MouseButton> {
    match args.get("button").and_then(Value::as_str) {
        Some(b) => MouseButton::from_str(b),
        None => Ok(MouseButton::Left),
    }
}

fn rgba_to_rgb_bytes(img: &RgbaImage) -> Vec<u8> {
    let raw = img.as_raw();
    let mut rgb = Vec::with_capacity((raw.len() / 4) * 3);
    for px in raw.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    rgb
}

fn encode_rgb_jpeg(img: &RgbaImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = rgba_to_rgb_bytes(img);
    let mut buf = Vec::with_capacity(rgb.len() / 16);
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode(
            &rgb,
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .context("Failed to encode JPEG screenshot")?;
    Ok(buf)
}

fn encode_rgb_png(img: &RgbaImage) -> Result<Vec<u8>> {
    let rgb = rgba_to_rgb_bytes(img);
    let mut buf = Vec::with_capacity(rgb.len() / 6);
    let encoder =
        PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, PngFilterType::Adaptive);
    encoder
        .write_image(
            &rgb,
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

async fn write_json_line<W: AsyncWriteExt + Unpin>(writer: &mut W, val: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(val)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WindowInfo;
    use async_trait::async_trait;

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
        async fn capture_screen(&self, _region: Option<Rect>) -> Result<RgbaImage> {
            Ok(RgbaImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
    }

    #[tokio::test]
    async fn handles_initialize_tools_list_and_read_only_guard() {
        let mut srv = McpServer::with_backend(Box::new(DummyBackend), true);

        let init = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
            .await
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "linux-desktop-mcp");

        assert!(
            srv.handle_request(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .await
                .is_none()
        );

        let list = srv
            .handle_request(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .await
            .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 13);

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
        let img = RgbaImage::new(64, 48);
        let jpg = encode_rgb_jpeg(&img, 80).unwrap();
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]); // JPEG SOI magic
        let png = encode_rgb_png(&img).unwrap();
        assert_eq!(&png[..4], &[0x89, b'P', b'N', b'G']); // PNG magic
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
            .resolve_target(&args, "element_id", "x", "y")
            .unwrap_err();
        assert!(format!("{err}").contains("desktop_snapshot"));

        srv.last_shot = Some(shot_transform(Rect::new(100, 50, 800, 600), 400, 300));
        assert_eq!(
            srv.resolve_target(&args, "element_id", "x", "y").unwrap(),
            (120, 90)
        );
        // Default / explicit "screen" is passed through untouched.
        let plain = json!({ "x": 10, "y": 20 });
        assert_eq!(
            srv.resolve_target(&plain, "element_id", "x", "y").unwrap(),
            (10, 20)
        );
        let bad = json!({ "x": 1, "y": 2, "coord_space": "nope" });
        assert!(srv.resolve_target(&bad, "element_id", "x", "y").is_err());

        // desktop_focus clears the transform.
        srv.handle_request(json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": "desktop_focus", "arguments": { "window_id": "0x1" } }
        }))
        .await
        .unwrap();
        assert!(srv.last_shot.is_none());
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

        // Regular files are never removed; real sockets are.
        let file = base.join("regular");
        std::fs::write(&file, b"x").unwrap();
        assert!(remove_stale_socket(&file).is_err());
        assert!(file.exists());
        let sock = base.join("s.sock");
        let _l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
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
        async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbaImage> {
            Ok(RgbaImage::new(1, 1))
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
    fn diff_baseline_resets_on_scope_change() {
        let prev = PrevView {
            window_key: "w".into(),
            view_key: "v".into(),
            scope_key: "scoped to modal dialog \"Save\"".into(),
            lines: vec![("e1".into(), "btn OK".into())],
        };
        // Same scope: diff against the previous lines.
        let (b, changed) = diff_baseline(Some(&prev), "w", "v", "scoped to modal dialog \"Save\"");
        assert!(b.is_some() && !changed);
        // Modal closed: no baseline, flagged as a scope change.
        let (b, changed) = diff_baseline(Some(&prev), "w", "v", "");
        assert!(b.is_none() && changed);
        // Different window or view: plain full snapshot, no note.
        let (b, changed) = diff_baseline(Some(&prev), "other", "v", "");
        assert!(b.is_none() && !changed);
        assert!(diff_baseline(None, "w", "v", "").0.is_none());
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

        let many: Vec<Value> = (0..21)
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
}
