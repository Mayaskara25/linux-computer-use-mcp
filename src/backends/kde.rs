use std::collections::HashMap;
use std::io::Read as _;
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use evdev::Key;
use image::RgbImage;
use serde::Deserialize;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio::task::JoinHandle;
use zbus::zvariant::{Fd, OwnedObjectPath, OwnedValue, Value};

use crate::backends::portal::PortalBackend;
use crate::backends::portal::futures_util_shim::NextMessage;
use crate::backends::{CompositorBackend, WindowEvent, WindowEventKind};
use crate::input::uinput::{
    CompositorBinding, MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER, ascii_to_key,
};
use crate::types::{Rect, WindowInfo};

const KWIN_BUS: &str = "org.kde.KWin";
const KWIN_SCRIPTING_PATH: &str = "/Scripting";
const KWIN_SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";
const KWIN_SCRIPT_IFACE: &str = "org.kde.kwin.Script";

const SCREENSHOT2_BUS: &str = "org.kde.KWin.ScreenShot2";
const SCREENSHOT2_PATH: &str = "/org/kde/KWin/ScreenShot2";
const SCREENSHOT2_IFACE: &str = "org.kde.KWin.ScreenShot2";

const KGLOBALACCEL_BUS: &str = "org.kde.kglobalaccel";
const KGLOBALACCEL_PATH: &str = "/kglobalaccel";
const KGLOBALACCEL_IFACE: &str = "org.kde.KGlobalAccel";
const KGLOBALACCEL_COMPONENT_IFACE: &str = "org.kde.kglobalaccel.Component";

const CALLBACK_PATH: &str = "/io/github/linux_desktop_mcp/KWinCallback";
const CALLBACK_IFACE: &str = "io.github.linux_desktop_mcp.KWinCallback";

const KWIN_DBUS_TIMEOUT: Duration = Duration::from_secs(3);
const KWIN_SCRIPT_TIMEOUT: Duration = Duration::from_secs(3);
const KWIN_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
const KWIN_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(5);
const KGLOBALACCEL_TIMEOUT: Duration = Duration::from_secs(3);

/// Hard cap on raw screenshot payload read from the ScreenShot2 pipe (128 MiB).
const MAX_SCREENSHOT_BYTES: usize = 128 * 1024 * 1024;
const MAX_SCREENSHOT_DIM: u32 = 16_384;
const MAX_WINDOW_ID_LEN: usize = 256;
const MAX_WORKSPACE_LEN: usize = 128;

// Embedded KWin 6 JavaScript scripts.
const SCRIPT_LIST_WINDOWS: &str = include_str!("kwin_scripts/list_windows.js");
const SCRIPT_DESKTOP_BOUNDS: &str = include_str!("kwin_scripts/desktop_bounds.js");
const SCRIPT_VISIBLE_WORKSPACES: &str = include_str!("kwin_scripts/visible_workspaces.js");
const SCRIPT_CURSOR_POS: &str = include_str!("kwin_scripts/cursor_pos.js");
const SCRIPT_FOCUS_WINDOW: &str = include_str!("kwin_scripts/focus_window.js");
const SCRIPT_MOVE_WINDOW: &str = include_str!("kwin_scripts/move_window.js");
const SCRIPT_SET_GEOMETRY: &str = include_str!("kwin_scripts/set_geometry.js");
const SCRIPT_WINDOW_EVENTS: &str = include_str!("kwin_scripts/window_events.js");

// Qt::KeyboardModifier bit flags from <qnamespace.h>.
const QT_MOD_SHIFT: i32 = 0x0200_0000;
const QT_MOD_CTRL: i32 = 0x0400_0000;
const QT_MOD_ALT: i32 = 0x0800_0000;
const QT_MOD_META: i32 = 0x1000_0000;
const QT_KEY_MASK: i32 = 0x01FF_FFFF;

// QImage::Format numeric values from <qimage.h>.
const QIMAGE_FORMAT_RGB32: u32 = 4;
const QIMAGE_FORMAT_ARGB32: u32 = 5;
const QIMAGE_FORMAT_ARGB32_PREMULTIPLIED: u32 = 6;
const QIMAGE_FORMAT_RGB888: u32 = 13;
const QIMAGE_FORMAT_RGBX8888: u32 = 16;
const QIMAGE_FORMAT_RGBA8888: u32 = 17;
const QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED: u32 = 18;
const QIMAGE_FORMAT_BGR888: u32 = 29;

static SCRIPT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Tuple layout returned by `org.kde.kglobalaccel.Component.allShortcutInfos()` (`a(ssssssaiai)`).
pub type KGlobalShortcutTuple = (
    String,
    String,
    String,
    String,
    String,
    String,
    Vec<i32>,
    Vec<i32>,
);

#[derive(Debug, Clone)]
struct RawKWinEvent {
    kind: String,
    payload: String,
}

#[derive(Debug)]
struct CallbackState {
    pending: StdMutex<HashMap<String, oneshot::Sender<String>>>,
    event_tx: broadcast::Sender<RawKWinEvent>,
}

impl CallbackState {
    fn new() -> Self {
        let (event_tx, _) = broadcast::channel(256);
        Self {
            pending: StdMutex::new(HashMap::new()),
            event_tx,
        }
    }

    fn deliver_reply(&self, token: &str, payload: String) {
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token);
        if let Some(tx) = sender {
            let _ = tx.send(payload);
        }
    }

    fn deliver_event(&self, kind: String, payload: String) {
        let _ = self.event_tx.send(RawKWinEvent { kind, payload });
    }
}

struct KWinCallbackInterface(Arc<CallbackState>);

#[zbus::interface(name = "io.github.linux_desktop_mcp.KWinCallback")]
impl KWinCallbackInterface {
    async fn reply(&self, token: String, payload: String) {
        self.0.deliver_reply(&token, payload);
    }

    async fn event(&self, kind: String, payload: String) {
        self.0.deliver_event(kind, payload);
    }
}

/// Private temp JS script file removed automatically on drop.
struct TempScriptFile {
    path: PathBuf,
}

impl TempScriptFile {
    fn write(name: &str, content: &str) -> Result<Self> {
        let dir = ensure_private_script_dir()?;
        let path = dir.join(format!("{name}.js"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("Failed to create KWin script file {}", path.display()))?;
        use std::io::Write as _;
        if let Err(err) = file.write_all(content.as_bytes()) {
            let _ = std::fs::remove_file(&path);
            return Err(err)
                .with_context(|| format!("Failed to write KWin script file {}", path.display()));
        }
        Ok(Self { path })
    }

    fn path_str(&self) -> Result<&str> {
        self.path
            .to_str()
            .ok_or_else(|| anyhow!("KWin script path is not valid UTF-8"))
    }
}

impl Drop for TempScriptFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct PendingTokenGuard<'a> {
    state: &'a CallbackState,
    token: String,
    active: bool,
}

impl<'a> PendingTokenGuard<'a> {
    fn insert(state: &'a CallbackState, token: String, tx: oneshot::Sender<String>) -> Self {
        state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token.clone(), tx);
        Self {
            state,
            token,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingTokenGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.state
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.token);
        }
    }
}

fn ensure_private_script_dir() -> Result<PathBuf> {
    let uid = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX);
    let base = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("linux-desktop-mcp").join("kwin"),
        None => std::env::temp_dir()
            .join(format!("linux-desktop-mcp-{uid}"))
            .join("kwin"),
    };
    if !base.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .with_context(|| {
                format!(
                    "Failed to create private KWin script dir {}",
                    base.display()
                )
            })?;
    }
    let meta = std::fs::symlink_metadata(&base)
        .with_context(|| format!("Failed to stat KWin script dir {}", base.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        bail!(
            "Refusing to use non-directory KWin script path {}",
            base.display()
        );
    }
    if uid != u32::MAX && meta.uid() != uid {
        bail!(
            "Refusing to use KWin script dir {} owned by uid {}",
            base.display(),
            meta.uid()
        );
    }
    let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
    Ok(base)
}

/// KDE Plasma (Wayland) backend using KWin 6 scripting over D-Bus,
/// `org.kde.KWin.ScreenShot2` (with strict portal fallback when unauthorized),
/// and `org.kde.kglobalaccel` for live compositor shortcuts.
#[derive(Clone)]
pub struct KdeBackend {
    conn: Arc<Mutex<Option<zbus::Connection>>>,
    /// KWin 6's `/Scripting` service fails/drops overlapping `loadScript`/`run`/`stop` calls.
    script_lock: Arc<Mutex<()>>,
    callback: Arc<CallbackState>,
    portal: Arc<PortalBackend>,
    portal_warned: Arc<AtomicBool>,
}

impl std::fmt::Debug for KdeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KdeBackend").finish()
    }
}

impl Default for KdeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl KdeBackend {
    pub fn new() -> Self {
        Self {
            conn: Arc::new(Mutex::new(None)),
            script_lock: Arc::new(Mutex::new(())),
            callback: Arc::new(CallbackState::new()),
            portal: Arc::new(PortalBackend::new("kde-portal")),
            portal_warned: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn connection(&self) -> Result<zbus::Connection> {
        let mut guard = self.conn.lock().await;
        if let Some(conn) = guard.as_ref() {
            return Ok(conn.clone());
        }
        let conn = tokio::time::timeout(
            KWIN_DBUS_TIMEOUT,
            zbus::connection::Builder::session()
                .context("Failed to create session D-Bus builder for KWin")?
                .serve_at(
                    CALLBACK_PATH,
                    KWinCallbackInterface(Arc::clone(&self.callback)),
                )
                .context("Failed to register KWin callback D-Bus object")?
                .build(),
        )
        .await
        .context("Timed out connecting to session D-Bus for KWin")?
        .context("Failed to connect to session D-Bus for KWin")?;
        *guard = Some(conn.clone());
        Ok(conn)
    }

    async fn reset_connection(&self) {
        *self.conn.lock().await = None;
    }

    fn is_transport_error(err: &zbus::Error) -> bool {
        matches!(
            err,
            zbus::Error::InputOutput(_) | zbus::Error::MissingField | zbus::Error::Failure(_)
        ) || err
            .to_string()
            .to_ascii_lowercase()
            .contains("disconnected")
            || err.to_string().to_ascii_lowercase().contains("broken pipe")
            || err
                .to_string()
                .to_ascii_lowercase()
                .contains("connection closed")
    }

    async fn run_script(&self, body: &str, extra_bindings: &[(&str, &str)]) -> Result<String> {
        let _script_guard = self.script_lock.lock().await;
        let conn = self.connection().await?;
        let unique_name = conn
            .unique_name()
            .ok_or_else(|| anyhow!("Session D-Bus connection has no unique name"))?
            .to_string();

        let seq = SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("ldm_{}_{seq}", std::process::id());
        let script_name = token.clone();
        let source = build_script_source(&unique_name, &token, extra_bindings, body)?;
        let temp_file = TempScriptFile::write(&script_name, &source)?;
        let path_str = temp_file.path_str()?.to_string();

        let (tx, rx) = oneshot::channel();
        let mut pending_guard = PendingTokenGuard::insert(&self.callback, token.clone(), tx);

        let load_res = tokio::time::timeout(
            KWIN_DBUS_TIMEOUT,
            conn.call_method(
                Some(KWIN_BUS),
                KWIN_SCRIPTING_PATH,
                Some(KWIN_SCRIPTING_IFACE),
                "loadScript",
                &(path_str.as_str(), script_name.as_str()),
            ),
        )
        .await;

        let script_id: i32 = match load_res {
            Ok(Ok(reply)) => reply
                .body()
                .deserialize()
                .context("Invalid reply from KWin Scripting.loadScript")?,
            Ok(Err(err)) => {
                if Self::is_transport_error(&err) {
                    self.reset_connection().await;
                }
                return Err(err).context("KWin Scripting.loadScript failed");
            }
            Err(_) => bail!(
                "Timed out calling KWin Scripting.loadScript after {}s",
                KWIN_DBUS_TIMEOUT.as_secs()
            ),
        };

        if script_id < 0 {
            bail!("KWin Scripting.loadScript returned negative script id {script_id}");
        }

        let script_path = format!("/Scripting/Script{script_id}");
        let run_res = tokio::time::timeout(
            KWIN_DBUS_TIMEOUT,
            conn.call_method(
                Some(KWIN_BUS),
                script_path.as_str(),
                Some(KWIN_SCRIPT_IFACE),
                "run",
                &(),
            ),
        )
        .await;

        let payload_res = match run_res {
            Ok(Ok(_)) => match tokio::time::timeout(KWIN_SCRIPT_TIMEOUT, rx).await {
                Ok(Ok(payload)) => {
                    pending_guard.disarm();
                    Ok(payload)
                }
                Ok(Err(_)) => Err(anyhow!("KWin script callback channel dropped before reply")),
                Err(_) => Err(anyhow!(
                    "Timed out waiting for KWin script callback after {}s",
                    KWIN_SCRIPT_TIMEOUT.as_secs()
                )),
            },
            Ok(Err(err)) => {
                if Self::is_transport_error(&err) {
                    self.reset_connection().await;
                }
                Err(anyhow!(err)).context("KWin Script.run failed")
            }
            Err(_) => Err(anyhow!(
                "Timed out calling KWin Script.run after {}s",
                KWIN_DBUS_TIMEOUT.as_secs()
            )),
        };

        // Always stop/unload the script so scripts never accumulate in KWin.
        cleanup_kwin_script(&conn, script_id, &script_name).await;
        drop(temp_file);
        drop(pending_guard);
        payload_res
    }

    async fn capture_via_screenshot2(&self, region: Option<Rect>) -> Result<RgbImage> {
        let conn = self.connection().await?;
        capture_with_screenshot2(&conn, region).await
    }
}

fn build_script_source(
    unique_bus_name: &str,
    token: &str,
    extra_bindings: &[(&str, &str)],
    body: &str,
) -> Result<String> {
    let mut src = String::with_capacity(body.len() + 256);
    src.push_str(&format!(
        "var __SVC = {};\nvar __PATH = {};\nvar __IFACE = {};\nvar __TOKEN = {};\n",
        serde_json::to_string(unique_bus_name)?,
        serde_json::to_string(CALLBACK_PATH)?,
        serde_json::to_string(CALLBACK_IFACE)?,
        serde_json::to_string(token)?,
    ));
    for (ident, value) in extra_bindings {
        if !ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            bail!("Invalid JS binding identifier `{ident}`");
        }
        src.push_str(&format!(
            "var {ident} = {};\n",
            serde_json::to_string(value)?
        ));
    }
    src.push_str(body);
    Ok(src)
}

async fn cleanup_kwin_script(conn: &zbus::Connection, script_id: i32, script_name: &str) {
    let script_path = format!("/Scripting/Script{script_id}");
    // On KWin 6.8.4 `Script.stop()` automatically unloads the script.
    let stop_ok = matches!(
        tokio::time::timeout(
            KWIN_CLEANUP_TIMEOUT,
            conn.call_method(
                Some(KWIN_BUS),
                script_path.as_str(),
                Some(KWIN_SCRIPT_IFACE),
                "stop",
                &(),
            ),
        )
        .await,
        Ok(Ok(_))
    );
    if !stop_ok {
        let _ = tokio::time::timeout(
            KWIN_CLEANUP_TIMEOUT,
            conn.call_method(
                Some(KWIN_BUS),
                KWIN_SCRIPTING_PATH,
                Some(KWIN_SCRIPTING_IFACE),
                "unloadScript",
                &(script_name,),
            ),
        )
        .await;
    }
}

async fn load_and_run_event_script(
    conn: &zbus::Connection,
    unique_name: &str,
) -> Result<(i32, String, TempScriptFile)> {
    let seq = SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
    let script_name = format!("ldm_evt_{}_{seq}", std::process::id());
    let source = build_script_source(unique_name, &script_name, &[], SCRIPT_WINDOW_EVENTS)?;
    let temp_file = TempScriptFile::write(&script_name, &source)?;
    let path_str = temp_file.path_str()?.to_string();

    let reply = tokio::time::timeout(
        KWIN_DBUS_TIMEOUT,
        conn.call_method(
            Some(KWIN_BUS),
            KWIN_SCRIPTING_PATH,
            Some(KWIN_SCRIPTING_IFACE),
            "loadScript",
            &(path_str.as_str(), script_name.as_str()),
        ),
    )
    .await
    .context("Timed out loading KWin event script")?
    .context("Failed to load KWin event script")?;

    let script_id: i32 = reply
        .body()
        .deserialize()
        .context("Invalid script id returned for KWin event script")?;
    if script_id < 0 {
        bail!("KWin returned negative script id {script_id} for event script");
    }

    let script_path = format!("/Scripting/Script{script_id}");
    if let Err(err) = tokio::time::timeout(
        KWIN_DBUS_TIMEOUT,
        conn.call_method(
            Some(KWIN_BUS),
            script_path.as_str(),
            Some(KWIN_SCRIPT_IFACE),
            "run",
            &(),
        ),
    )
    .await
    .context("Timed out starting KWin event script")
    .and_then(|r| r.context("Failed to start KWin event script"))
    {
        cleanup_kwin_script(conn, script_id, &script_name).await;
        return Err(err);
    }

    Ok((script_id, script_name, temp_file))
}

struct EventScriptGuard {
    conn: zbus::Connection,
    script_id: i32,
    script_name: String,
    _temp_file: TempScriptFile,
    cleaned: bool,
}

impl EventScriptGuard {
    async fn stop(mut self) {
        self.cleaned = true;
        cleanup_kwin_script(&self.conn, self.script_id, &self.script_name).await;
    }
}

impl Drop for EventScriptGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        // Best-effort async cleanup when the subscriber task is aborted.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let conn = self.conn.clone();
            let id = self.script_id;
            let name = self.script_name.clone();
            handle.spawn(async move {
                cleanup_kwin_script(&conn, id, &name).await;
            });
        }
    }
}

async fn query_name_owner(conn: &zbus::Connection, name: &str) -> Option<String> {
    let reply = tokio::time::timeout(
        KWIN_CLEANUP_TIMEOUT,
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(name,),
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<String>().ok()
}

async fn run_kwin_event_loop(backend: KdeBackend, tx: UnboundedSender<WindowEvent>) {
    let mut rx = backend.callback.event_tx.subscribe();
    let conn = match backend.connection().await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("linux-desktop-mcp: KDE window event stream D-Bus init failed: {err:#}");
            return;
        }
    };
    let Some(unique_name) = conn.unique_name().map(|u| u.to_string()) else {
        return;
    };

    // Watch org.kde.KWin ownership so we reload the event script after a KWin restart.
    let mut owner_stream = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus")
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.arg(0, KWIN_BUS))
        .map(|b| b.build())
    {
        Ok(rule) => zbus::MessageStream::for_match_rule(rule, &conn, Some(16))
            .await
            .ok(),
        Err(_) => None,
    };

    let mut active_guard: Option<EventScriptGuard> = None;
    let mut last_owner: Option<String> = query_name_owner(&conn, KWIN_BUS).await;

    {
        let _script_guard = backend.script_lock.lock().await;
        if let Ok((id, name, temp)) = load_and_run_event_script(&conn, &unique_name).await {
            active_guard = Some(EventScriptGuard {
                conn: conn.clone(),
                script_id: id,
                script_name: name,
                _temp_file: temp,
                cleaned: false,
            });
        }
    }

    let mut retry_delay = Duration::from_millis(500);
    loop {
        tokio::select! {
            _ = tx.closed() => break,
            evt_res = rx.recv() => {
                match evt_res {
                    Ok(raw) => {
                        if let Some(evt) = parse_kwin_window_event(&raw.kind, &raw.payload)
                            && tx.send(evt).is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            maybe_msg = async {
                match owner_stream.as_mut() {
                    Some(stream) => stream.next_msg().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(Ok(msg)) = maybe_msg
                    && let Ok((name, _old_owner, new_owner)) =
                        msg.body().deserialize::<(String, String, String)>()
                    && name == KWIN_BUS
                {
                    if new_owner.is_empty() {
                        last_owner = None;
                        active_guard = None;
                    } else if last_owner.as_deref() != Some(new_owner.as_str()) {
                        last_owner = Some(new_owner);
                        if let Some(guard) = active_guard.take() {
                            guard.stop().await;
                        }
                        // Give the restarted KWin instance a moment to expose /Scripting.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        let _script_guard = backend.script_lock.lock().await;
                        if let Ok((id, sname, temp)) =
                            load_and_run_event_script(&conn, &unique_name).await
                        {
                            active_guard = Some(EventScriptGuard {
                                conn: conn.clone(),
                                script_id: id,
                                script_name: sname,
                                _temp_file: temp,
                                cleaned: false,
                            });
                            retry_delay = Duration::from_millis(500);
                        }
                    }
                }
            }
            _ = tokio::time::sleep(retry_delay), if active_guard.is_none() => {
                if query_name_owner(&conn, KWIN_BUS).await.is_some() {
                    let _script_guard = backend.script_lock.lock().await;
                    if let Ok((id, sname, temp)) =
                        load_and_run_event_script(&conn, &unique_name).await
                    {
                        active_guard = Some(EventScriptGuard {
                            conn: conn.clone(),
                            script_id: id,
                            script_name: sname,
                            _temp_file: temp,
                            cleaned: false,
                        });
                        retry_delay = Duration::from_millis(500);
                    } else {
                        retry_delay = (retry_delay * 2).min(Duration::from_secs(5));
                    }
                } else {
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(5));
                }
            }
        }
    }

    if let Some(guard) = active_guard {
        guard.stop().await;
    }
}

async fn capture_with_screenshot2(
    conn: &zbus::Connection,
    region: Option<Rect>,
) -> Result<RgbImage> {
    if let Some(r) = region
        && !r.is_non_empty()
    {
        bail!("Capture region must have non-zero width and height");
    }

    let (read_end, write_end) =
        std::io::pipe().context("Failed to create pipe for KWin ScreenShot2")?;

    // Drain the pipe concurrently on a blocking thread so captures larger than the 64 KiB
    // kernel pipe buffer never deadlock KWin while it writes the frame.
    let reader = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(1024 * 1024);
        let mut limited = read_end.take((MAX_SCREENSHOT_BYTES + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .context("Failed reading raw pixels from KWin ScreenShot2 pipe")?;
        if buf.len() > MAX_SCREENSHOT_BYTES {
            bail!(
                "KWin ScreenShot2 frame exceeded maximum allowed size ({MAX_SCREENSHOT_BYTES} bytes)"
            );
        }
        Ok(buf)
    });

    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("include-cursor", Value::Bool(false));
    options.insert("native-resolution", Value::Bool(false));

    let call_res = tokio::time::timeout(SCREENSHOT_TIMEOUT, async {
        let fd = Fd::from(write_end.as_fd());
        match region {
            Some(r) => {
                conn.call_method(
                    Some(SCREENSHOT2_BUS),
                    SCREENSHOT2_PATH,
                    Some(SCREENSHOT2_IFACE),
                    "CaptureArea",
                    &(r.x, r.y, r.width, r.height, options, fd),
                )
                .await
            }
            None => {
                conn.call_method(
                    Some(SCREENSHOT2_BUS),
                    SCREENSHOT2_PATH,
                    Some(SCREENSHOT2_IFACE),
                    "CaptureWorkspace",
                    &(options, fd),
                )
                .await
            }
        }
    })
    .await;

    // Crucial: drop the write end immediately so the reader thread sees EOF even on error.
    drop(write_end);

    let reply = call_res
        .context("Timed out calling org.kde.KWin.ScreenShot2")?
        .context("org.kde.KWin.ScreenShot2 call failed")?;

    let meta: HashMap<String, OwnedValue> = reply
        .body()
        .deserialize()
        .context("Failed to deserialize KWin ScreenShot2 metadata")?;

    let raw_bytes = tokio::time::timeout(SCREENSHOT_TIMEOUT, reader)
        .await
        .context("Timed out waiting for KWin ScreenShot2 pixel stream EOF")?
        .context("KWin ScreenShot2 reader task panicked")??;

    tokio::task::spawn_blocking(move || decode_screenshot2_raw(&meta, &raw_bytes))
        .await
        .context("KWin ScreenShot2 decode task panicked")?
}

/// Returns `true` only when `ScreenShot2` failed because it is unauthorized or the interface
/// is unavailable on this KWin version/session. Real capture errors (invalid region, cancelled,
/// timeout, pipe I/O, malformed pixel buffer) must NEVER be masked by a portal fallback.
pub fn is_screenshot2_fallback_error(err: &anyhow::Error) -> bool {
    // Check structured zbus error names first when available.
    for cause in err.chain() {
        if let Some(zerr) = cause.downcast_ref::<zbus::Error>()
            && let zbus::Error::MethodError(name, _, _) = zerr
        {
            let n = name.as_str();
            if n == "org.kde.KWin.ScreenShot2.Error.NotAuthorized"
                || n == "org.freedesktop.DBus.Error.AccessDenied"
                || n == "org.freedesktop.DBus.Error.ServiceUnknown"
                || n == "org.freedesktop.DBus.Error.NameHasNoOwner"
                || n == "org.freedesktop.DBus.Error.UnknownObject"
                || n == "org.freedesktop.DBus.Error.UnknownInterface"
                || n == "org.freedesktop.DBus.Error.UnknownMethod"
            {
                return true;
            }
            return false;
        }
    }

    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("error.notauthorized")
        || msg.contains("not authorized")
        || msg.contains("org.freedesktop.dbus.error.serviceunknown")
        || msg.contains("org.freedesktop.dbus.error.namehasnoowner")
        || msg.contains("org.freedesktop.dbus.error.unknownobject")
        || msg.contains("org.freedesktop.dbus.error.unknowninterface")
        || msg.contains("org.freedesktop.dbus.error.unknownmethod")
}

fn owned_value_to_u32(v: &OwnedValue) -> Option<u32> {
    let cloned = v.try_clone().ok()?;
    if let Ok(x) = u32::try_from(cloned.try_clone().ok()?) {
        return Some(x);
    }
    if let Ok(x) = i32::try_from(cloned.try_clone().ok()?) {
        return u32::try_from(x).ok();
    }
    if let Ok(x) = u64::try_from(cloned.try_clone().ok()?) {
        return u32::try_from(x).ok();
    }
    i64::try_from(cloned)
        .ok()
        .and_then(|x| u32::try_from(x).ok())
}

fn owned_value_to_string(v: &OwnedValue) -> Option<String> {
    String::try_from(v.try_clone().ok()?).ok()
}

/// Decode raw bytes returned by `org.kde.KWin.ScreenShot2` using its metadata vardict.
pub fn decode_screenshot2_raw(meta: &HashMap<String, OwnedValue>, raw: &[u8]) -> Result<RgbImage> {
    if let Some(ty) = meta.get("type").and_then(owned_value_to_string)
        && ty != "raw"
    {
        bail!("Unsupported KWin ScreenShot2 payload type `{ty}` (expected `raw`)");
    }

    let width = meta
        .get("width")
        .and_then(owned_value_to_u32)
        .ok_or_else(|| anyhow!("ScreenShot2 metadata missing `width`"))?;
    let height = meta
        .get("height")
        .and_then(owned_value_to_u32)
        .ok_or_else(|| anyhow!("ScreenShot2 metadata missing `height`"))?;
    let stride = meta
        .get("stride")
        .and_then(owned_value_to_u32)
        .ok_or_else(|| anyhow!("ScreenShot2 metadata missing `stride`"))?;
    let format = meta
        .get("format")
        .and_then(owned_value_to_u32)
        .ok_or_else(|| anyhow!("ScreenShot2 metadata missing `format`"))?;

    if width == 0 || height == 0 {
        bail!("ScreenShot2 returned empty image dimensions ({width}x{height})");
    }
    if width > MAX_SCREENSHOT_DIM || height > MAX_SCREENSHOT_DIM {
        bail!(
            "ScreenShot2 image dimensions ({width}x{height}) exceed limit ({MAX_SCREENSHOT_DIM})"
        );
    }

    let bpp: usize = match format {
        QIMAGE_FORMAT_RGB32
        | QIMAGE_FORMAT_ARGB32
        | QIMAGE_FORMAT_ARGB32_PREMULTIPLIED
        | QIMAGE_FORMAT_RGBX8888
        | QIMAGE_FORMAT_RGBA8888
        | QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED => 4,
        QIMAGE_FORMAT_RGB888 | QIMAGE_FORMAT_BGR888 => 3,
        other => bail!("Unsupported KWin ScreenShot2 QImage::Format {other}"),
    };

    let w = width as usize;
    let h = height as usize;
    let row_stride = stride as usize;
    let min_stride = w
        .checked_mul(bpp)
        .ok_or_else(|| anyhow!("ScreenShot2 row size overflow"))?;
    if row_stride < min_stride {
        bail!("ScreenShot2 stride {row_stride} is smaller than width*bpp ({min_stride})");
    }
    let required_bytes = row_stride
        .checked_mul(h)
        .ok_or_else(|| anyhow!("ScreenShot2 buffer size overflow"))?;
    if required_bytes > MAX_SCREENSHOT_BYTES {
        bail!("ScreenShot2 buffer size ({required_bytes} bytes) exceeds cap");
    }
    if raw.len() < required_bytes {
        bail!(
            "ScreenShot2 buffer truncated: got {} bytes, expected at least {required_bytes} ({width}x{height}, stride {stride}, format {format})",
            raw.len()
        );
    }

    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        let src_row = &raw[y * row_stride..y * row_stride + min_stride];
        let dst_row = &mut out[y * w * 3..(y + 1) * w * 3];
        match format {
            QIMAGE_FORMAT_RGB32 | QIMAGE_FORMAT_ARGB32 => {
                // Little-endian 0xAARRGGBB -> bytes [B, G, R, A].
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                }
            }
            QIMAGE_FORMAT_ARGB32_PREMULTIPLIED => {
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                {
                    let a = src[3];
                    if a == 255 || a == 0 {
                        dst[0] = src[2];
                        dst[1] = src[1];
                        dst[2] = src[0];
                    } else {
                        dst[0] = ((u16::from(src[2]) * 255) / u16::from(a)).min(255) as u8;
                        dst[1] = ((u16::from(src[1]) * 255) / u16::from(a)).min(255) as u8;
                        dst[2] = ((u16::from(src[0]) * 255) / u16::from(a)).min(255) as u8;
                    }
                }
            }
            QIMAGE_FORMAT_RGBX8888 | QIMAGE_FORMAT_RGBA8888 => {
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                }
            }
            QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED => {
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                {
                    let a = src[3];
                    if a == 255 || a == 0 {
                        dst[0] = src[0];
                        dst[1] = src[1];
                        dst[2] = src[2];
                    } else {
                        dst[0] = ((u16::from(src[0]) * 255) / u16::from(a)).min(255) as u8;
                        dst[1] = ((u16::from(src[1]) * 255) / u16::from(a)).min(255) as u8;
                        dst[2] = ((u16::from(src[2]) * 255) / u16::from(a)).min(255) as u8;
                    }
                }
            }
            QIMAGE_FORMAT_RGB888 => {
                dst_row.copy_from_slice(src_row);
            }
            QIMAGE_FORMAT_BGR888 => {
                for (src, dst) in src_row
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                }
            }
            _ => unreachable!(),
        }
    }

    RgbImage::from_raw(width, height, out)
        .ok_or_else(|| anyhow!("Failed to construct RgbImage from ScreenShot2 buffer"))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KWinWindowJson {
    id: String,
    #[serde(default)]
    pid: Option<i32>,
    #[serde(default)]
    resource_class: String,
    #[serde(default)]
    resource_name: String,
    #[serde(default)]
    caption: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    #[serde(default)]
    desktops: Vec<i32>,
    #[serde(default)]
    on_all_desktops: bool,
    #[serde(default)]
    focused: bool,
}

#[derive(Debug, Deserialize)]
struct KWinRectJson {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KWinBoundsJson {
    #[serde(default)]
    screens: Vec<KWinRectJson>,
    #[serde(default)]
    virtual_screen_geometry: Option<KWinRectJson>,
}

#[derive(Debug, Deserialize)]
struct KWinVisibleDesktopsJson {
    desktops: Vec<i32>,
}

#[derive(Debug, Deserialize)]
struct KWinCursorJson {
    x: f64,
    y: f64,
}

#[derive(Debug, Deserialize)]
struct KWinActionResultJson {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KWinEventJson {
    id: String,
    #[serde(default)]
    resource_class: String,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    desktops: Vec<i32>,
    #[serde(default)]
    on_all_desktops: bool,
}

fn format_kwin_workspace(desktops: &[i32], on_all_desktops: bool) -> String {
    if on_all_desktops || desktops.is_empty() {
        return "all".to_string();
    }
    let mut nums: Vec<i32> = desktops.iter().copied().filter(|&n| n > 0).collect();
    nums.sort_unstable();
    nums.dedup();
    if nums.is_empty() {
        "all".to_string()
    } else if nums.len() == 1 {
        nums[0].to_string()
    } else {
        nums.iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Parse KWin 6 `list_windows.js` callback JSON into [`WindowInfo`] entries.
pub fn parse_kwin_windows_json(json: &str) -> Result<Vec<WindowInfo>> {
    let items: Vec<KWinWindowJson> =
        serde_json::from_str(json).context("Failed to parse KWin windows JSON")?;
    let mut out = Vec::with_capacity(items.len());
    for w in items {
        let width = w.width.round();
        let height = w.height.round();
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            continue;
        }
        let class = if !w.resource_class.trim().is_empty() {
            w.resource_class
        } else {
            w.resource_name
        };
        if class == "linux-desktop-mcp" {
            continue;
        }
        let workspace = format_kwin_workspace(&w.desktops, w.on_all_desktops);
        let rect = Rect::new(
            w.x.round() as i32,
            w.y.round() as i32,
            width as u32,
            height as u32,
        );
        out.push(WindowInfo {
            id: w.id,
            class,
            title: w.caption,
            workspace,
            rect,
            focused: w.focused,
            pid: w.pid.filter(|&p| p > 0),
        });
    }
    Ok(out)
}

/// Parse KWin 6 `desktop_bounds.js` callback JSON into a bounding [`Rect`].
pub fn parse_kwin_desktop_bounds_json(json: &str) -> Result<Rect> {
    let data: KWinBoundsJson =
        serde_json::from_str(json).context("Failed to parse KWin desktop bounds JSON")?;

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut found = false;

    for s in data.screens {
        if !s.x.is_finite()
            || !s.y.is_finite()
            || !s.width.is_finite()
            || !s.height.is_finite()
            || s.width <= 0.0
            || s.height <= 0.0
        {
            continue;
        }
        found = true;
        let x0 = s.x.round() as i32;
        let y0 = s.y.round() as i32;
        let x1 = (s.x + s.width).round() as i32;
        let y1 = (s.y + s.height).round() as i32;
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }

    if !found
        && let Some(vg) = data.virtual_screen_geometry
        && vg.x.is_finite()
        && vg.y.is_finite()
        && vg.width.is_finite()
        && vg.height.is_finite()
        && vg.width > 0.0
        && vg.height > 0.0
    {
        found = true;
        min_x = vg.x.round() as i32;
        min_y = vg.y.round() as i32;
        max_x = (vg.x + vg.width).round() as i32;
        max_y = (vg.y + vg.height).round() as i32;
    }

    if !found {
        bail!("No enabled KWin screens reported");
    }

    let total_w = u32::try_from(max_x.checked_sub(min_x).context("KWin width overflow")?)
        .context("Invalid KWin desktop width")?;
    let total_h = u32::try_from(max_y.checked_sub(min_y).context("KWin height overflow")?)
        .context("Invalid KWin desktop height")?;
    if total_w == 0 || total_h == 0 {
        bail!("KWin reported zero desktop bounds");
    }
    Ok(Rect::new(min_x, min_y, total_w, total_h))
}

/// Parse KWin 6 `visible_workspaces.js` callback JSON into deduplicated desktop numbers.
pub fn parse_kwin_visible_workspaces_json(json: &str) -> Result<Vec<String>> {
    let data: KWinVisibleDesktopsJson =
        serde_json::from_str(json).context("Failed to parse KWin visible desktops JSON")?;
    let mut out = Vec::new();
    for n in data.desktops {
        if n > 0 {
            let s = n.to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    if out.is_empty() {
        bail!("KWin reported no visible virtual desktops");
    }
    Ok(out)
}

/// Parse KWin 6 `cursor_pos.js` callback JSON into logical `(x, y)` coordinates.
pub fn parse_kwin_cursor_pos_json(json: &str) -> Result<(i32, i32)> {
    let pos: Option<KWinCursorJson> =
        serde_json::from_str(json).context("Failed to parse KWin cursorPos JSON")?;
    let p = pos.ok_or_else(|| anyhow!("KWin cursorPos returned null"))?;
    if !p.x.is_finite() || !p.y.is_finite() {
        bail!("KWin cursorPos returned non-finite coordinates");
    }
    Ok((p.x.round() as i32, p.y.round() as i32))
}

/// Parse KWin 6 `focus_window.js` / `move_window.js` callback JSON.
fn parse_kwin_action_result(json: &str, action: &str) -> Result<()> {
    let res: KWinActionResultJson = serde_json::from_str(json)
        .with_context(|| format!("Failed to parse KWin {action} JSON"))?;
    if res.ok {
        Ok(())
    } else {
        bail!(
            "KWin {action} failed: {}",
            res.error.unwrap_or_else(|| "unknown error".to_string())
        );
    }
}

/// Parse a KWin 6 window event callback into a [`WindowEvent`].
pub fn parse_kwin_window_event(kind: &str, payload: &str) -> Option<WindowEvent> {
    let event_kind = match kind {
        "opened" => WindowEventKind::Opened,
        "closed" => WindowEventKind::Closed,
        "focused" => WindowEventKind::Focused,
        _ => return None,
    };
    let ev: KWinEventJson = serde_json::from_str(payload).ok()?;
    if ev.id.trim().is_empty() || ev.resource_class == "linux-desktop-mcp" {
        return None;
    }
    Some(WindowEvent {
        kind: event_kind,
        window_id: ev.id,
        class: ev.resource_class,
        title: ev.caption,
        workspace: format_kwin_workspace(&ev.desktops, ev.on_all_desktops),
    })
}

fn validate_kwin_window_id(window_id: &str) -> Result<&str> {
    let trimmed = window_id.trim();
    if trimmed.is_empty() {
        bail!("window_id must not be empty");
    }
    if trimmed.len() > MAX_WINDOW_ID_LEN || trimmed.chars().any(char::is_control) {
        bail!("Invalid KWin window_id `{trimmed}`");
    }
    Ok(trimmed)
}

/// `__X`, `__Y`, `__W`, `__H` of the geometry script; empty where nothing changes.
fn kwin_geometry_bindings(position: Option<(i32, i32)>, size: Option<(u32, u32)>) -> [String; 4] {
    let text = |n: Option<i64>| n.map(|n| n.to_string()).unwrap_or_default();
    [
        text(position.map(|p| p.0.into())),
        text(position.map(|p| p.1.into())),
        text(size.map(|s| s.0.into())),
        text(size.map(|s| s.1.into())),
    ]
}

fn validate_kwin_workspace(workspace: &str) -> Result<&str> {
    let trimmed = workspace.trim();
    if trimmed.is_empty() {
        bail!("workspace must not be empty");
    }
    if trimmed.len() > MAX_WORKSPACE_LEN || trimmed.chars().any(char::is_control) {
        bail!("Invalid KWin workspace `{trimmed}`");
    }
    Ok(trimmed)
}

/// Decode a single Qt `QKeySequence` integer key code into `(modmask, evdev::Key)`.
pub fn decode_qt_key(qt_code: i32) -> Option<(u32, Key)> {
    if qt_code <= 0 {
        return None;
    }
    let mut mods = 0u32;
    if qt_code & QT_MOD_SHIFT != 0 {
        mods |= MOD_SHIFT;
    }
    if qt_code & QT_MOD_CTRL != 0 {
        mods |= MOD_CTRL;
    }
    if qt_code & QT_MOD_ALT != 0 {
        mods |= MOD_ALT;
    }
    if qt_code & QT_MOD_META != 0 {
        mods |= MOD_SUPER;
    }

    let base = qt_code & QT_KEY_MASK;
    let (key, extra_shift) = match base {
        0x41..=0x5A => {
            // Qt encodes letters as uppercase ASCII regardless of Shift state.
            let lower = (base as u8).to_ascii_lowercase() as char;
            (ascii_to_key(lower)?.0, false)
        }
        0x20..=0x7E => ascii_to_key(base as u8 as char)?,
        0x0100_0000 => (Key::KEY_ESC, false),
        0x0100_0001 => (Key::KEY_TAB, false),
        0x0100_0002 => (Key::KEY_TAB, true), // Qt::Key_Backtab
        0x0100_0003 => (Key::KEY_BACKSPACE, false),
        0x0100_0004 | 0x0100_0005 => (Key::KEY_ENTER, false),
        0x0100_0006 => (Key::KEY_INSERT, false),
        0x0100_0007 => (Key::KEY_DELETE, false),
        0x0100_0008 => (Key::KEY_PAUSE, false),
        0x0100_0009 | 0x0100_000A => (Key::KEY_SYSRQ, false),
        0x0100_0010 => (Key::KEY_HOME, false),
        0x0100_0011 => (Key::KEY_END, false),
        0x0100_0012 => (Key::KEY_LEFT, false),
        0x0100_0013 => (Key::KEY_UP, false),
        0x0100_0014 => (Key::KEY_RIGHT, false),
        0x0100_0015 => (Key::KEY_DOWN, false),
        0x0100_0016 => (Key::KEY_PAGEUP, false),
        0x0100_0017 => (Key::KEY_PAGEDOWN, false),
        0x0100_0020 => (Key::KEY_LEFTSHIFT, false),
        0x0100_0021 => (Key::KEY_LEFTCTRL, false),
        0x0100_0022 => (Key::KEY_LEFTMETA, false),
        0x0100_0023 => (Key::KEY_LEFTALT, false),
        0x0100_0024 => (Key::KEY_CAPSLOCK, false),
        0x0100_0030 => (Key::KEY_F1, false),
        0x0100_0031 => (Key::KEY_F2, false),
        0x0100_0032 => (Key::KEY_F3, false),
        0x0100_0033 => (Key::KEY_F4, false),
        0x0100_0034 => (Key::KEY_F5, false),
        0x0100_0035 => (Key::KEY_F6, false),
        0x0100_0036 => (Key::KEY_F7, false),
        0x0100_0037 => (Key::KEY_F8, false),
        0x0100_0038 => (Key::KEY_F9, false),
        0x0100_0039 => (Key::KEY_F10, false),
        0x0100_003A => (Key::KEY_F11, false),
        0x0100_003B => (Key::KEY_F12, false),
        0x0100_0053 => (Key::KEY_LEFTMETA, false),
        0x0100_0054 => (Key::KEY_RIGHTMETA, false),
        0x0100_0055 => (Key::KEY_COMPOSE, false),
        0x0100_1103 => (Key::KEY_RIGHTALT, false),
        _ => return None,
    };
    if extra_shift {
        mods |= MOD_SHIFT;
    }
    Some((mods, key))
}

/// Parse `org.kde.kglobalaccel.Component.allShortcutInfos()` tuples into [`CompositorBinding`]s.
///
/// Includes shortcuts from inactive components too: `.desktop` launcher bindings such as
/// `Ctrl+Alt+T` for Konsole have `isActive() == false` while the app is not running yet still
/// fire globally when pressed.
pub fn parse_kglobalaccel_shortcuts(infos: &[KGlobalShortcutTuple]) -> Vec<CompositorBinding> {
    let mut out = Vec::new();
    for info in infos {
        let (unique_name, friendly_name, _comp_unique, comp_friendly, _ctx_u, _ctx_f, keys, _def) =
            info;
        let label = if !friendly_name.trim().is_empty() {
            friendly_name.trim()
        } else {
            unique_name.trim()
        };
        let description = if !comp_friendly.trim().is_empty() && !label.is_empty() {
            format!("{} ({})", label, comp_friendly.trim())
        } else if !label.is_empty() {
            label.to_string()
        } else {
            comp_friendly.trim().to_string()
        };
        for &raw_key in keys {
            if raw_key == 0 {
                continue;
            }
            if let Some((modmask, key)) = decode_qt_key(raw_key) {
                out.push(CompositorBinding {
                    modmask,
                    key: Some(key),
                    catch_all: false,
                    description: description.clone(),
                });
            }
        }
    }
    out
}

async fn query_kglobalaccel_bindings(conn: &zbus::Connection) -> Result<Vec<CompositorBinding>> {
    let comp_reply = tokio::time::timeout(
        KGLOBALACCEL_TIMEOUT,
        conn.call_method(
            Some(KGLOBALACCEL_BUS),
            KGLOBALACCEL_PATH,
            Some(KGLOBALACCEL_IFACE),
            "allComponents",
            &(),
        ),
    )
    .await
    .context("Timed out calling org.kde.KGlobalAccel.allComponents")?
    .context("Failed calling org.kde.KGlobalAccel.allComponents")?;

    let components: Vec<OwnedObjectPath> = comp_reply
        .body()
        .deserialize()
        .context("Failed to deserialize org.kde.KGlobalAccel.allComponents reply")?;

    let mut all_infos = Vec::new();
    for comp_path in components {
        let reply = tokio::time::timeout(
            KGLOBALACCEL_TIMEOUT,
            conn.call_method(
                Some(KGLOBALACCEL_BUS),
                comp_path.as_str(),
                Some(KGLOBALACCEL_COMPONENT_IFACE),
                "allShortcutInfos",
                &(),
            ),
        )
        .await
        .with_context(|| {
            format!(
                "Timed out calling KGlobalAccel Component.allShortcutInfos on {}",
                comp_path.as_str()
            )
        })?
        .with_context(|| {
            format!(
                "Failed calling KGlobalAccel Component.allShortcutInfos on {}",
                comp_path.as_str()
            )
        })?;

        let infos: Vec<KGlobalShortcutTuple> = reply.body().deserialize().with_context(|| {
            format!(
                "Failed to deserialize allShortcutInfos from {}",
                comp_path.as_str()
            )
        })?;
        all_infos.extend(infos);
    }

    Ok(parse_kglobalaccel_shortcuts(&all_infos))
}

#[async_trait]
impl CompositorBackend for KdeBackend {
    fn name(&self) -> &'static str {
        "kde"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let payload = self.run_script(SCRIPT_LIST_WINDOWS, &[]).await?;
        parse_kwin_windows_json(&payload)
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let id = validate_kwin_window_id(window_id)?;
        let payload = self
            .run_script(SCRIPT_FOCUS_WINDOW, &[("__WIN_ID", id)])
            .await?;
        parse_kwin_action_result(&payload, "focus_window")
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        if let Some(r) = region
            && !r.is_non_empty()
        {
            bail!("Capture region must have non-zero width and height");
        }
        match self.capture_via_screenshot2(region).await {
            Ok(img) => Ok(img),
            Err(err) if is_screenshot2_fallback_error(&err) => {
                if !self.portal_warned.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "linux-desktop-mcp: ScreenShot2 unavailable/unauthorized ({err:#}); falling back to xdg-desktop-portal"
                    );
                }
                self.portal.capture_screen(region).await
            }
            Err(err) => Err(err),
        }
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        let payload = self.run_script(SCRIPT_DESKTOP_BOUNDS, &[]).await?;
        parse_kwin_desktop_bounds_json(&payload)
    }

    async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
        let payload = self.run_script(SCRIPT_VISIBLE_WORKSPACES, &[]).await?;
        parse_kwin_visible_workspaces_json(&payload).map(Some)
    }

    async fn move_window_to_workspace(&self, window_id: &str, workspace: &str) -> Result<bool> {
        let id = validate_kwin_window_id(window_id)?;
        let ws = validate_kwin_workspace(workspace)?;
        let payload = self
            .run_script(SCRIPT_MOVE_WINDOW, &[("__WIN_ID", id), ("__WORKSPACE", ws)])
            .await?;
        parse_kwin_action_result(&payload, "move_window_to_workspace")?;
        Ok(true)
    }

    async fn set_window_geometry(
        &self,
        window_id: &str,
        position: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
    ) -> Result<Option<String>> {
        let id = validate_kwin_window_id(window_id)?;
        let [x, y, w, h] = kwin_geometry_bindings(position, size);
        let payload = self
            .run_script(
                SCRIPT_SET_GEOMETRY,
                &[
                    ("__WIN_ID", id),
                    ("__X", &x),
                    ("__Y", &y),
                    ("__W", &w),
                    ("__H", &h),
                ],
            )
            .await?;
        parse_kwin_action_result(&payload, "set_window_geometry")?;
        Ok(None)
    }

    async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        let payload = self.run_script(SCRIPT_CURSOR_POS, &[]).await?;
        parse_kwin_cursor_pos_json(&payload).map(Some)
    }

    async fn key_bindings(&self) -> Result<Option<Vec<CompositorBinding>>> {
        let conn = self.connection().await?;
        match query_kglobalaccel_bindings(&conn).await {
            Ok(bindings) => Ok(Some(bindings)),
            Err(err) => {
                // Fail closed: never return Ok(None) when KGlobalAccel querying fails.
                Err(err)
            }
        }
    }

    fn supports_window_events(&self) -> bool {
        true
    }

    async fn subscribe_window_events(
        &self,
        tx: UnboundedSender<WindowEvent>,
    ) -> Result<Option<JoinHandle<()>>> {
        let backend = self.clone();
        let handle = tokio::spawn(async move {
            run_kwin_event_loop(backend, tx).await;
        });
        Ok(Some(handle))
    }
}

/// Probe whether `org.kde.KWin /Scripting` is reachable on the session D-Bus.
pub(crate) async fn probe_kwin_scripting_async() -> Result<()> {
    let conn = tokio::time::timeout(KWIN_PROBE_TIMEOUT, zbus::Connection::session())
        .await
        .context("Timed out connecting to session D-Bus")?
        .context("Failed to connect to session D-Bus")?;

    let owner_reply = tokio::time::timeout(
        KWIN_PROBE_TIMEOUT,
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(KWIN_BUS,),
        ),
    )
    .await
    .context("Timed out checking org.kde.KWin owner")?
    .context("Failed checking org.kde.KWin owner")?;

    let has_owner: bool = owner_reply
        .body()
        .deserialize()
        .context("Invalid reply from NameHasOwner(org.kde.KWin)")?;
    if !has_owner {
        bail!("org.kde.KWin is not owned on the session D-Bus");
    }

    let intro_reply = tokio::time::timeout(
        KWIN_PROBE_TIMEOUT,
        conn.call_method(
            Some(KWIN_BUS),
            KWIN_SCRIPTING_PATH,
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        ),
    )
    .await
    .context("Timed out introspecting org.kde.KWin /Scripting")?
    .context("Failed introspecting org.kde.KWin /Scripting")?;

    let xml: String = intro_reply
        .body()
        .deserialize()
        .context("Invalid XML reply from /Scripting Introspect")?;
    if !xml.contains(KWIN_SCRIPTING_IFACE) {
        bail!("org.kde.KWin /Scripting does not expose {KWIN_SCRIPTING_IFACE}");
    }
    Ok(())
}

/// Synchronous wrapper for [`probe_kwin_scripting_async`], safe both inside and outside a tokio
/// runtime (runs on a dedicated short-lived thread).
pub(crate) fn probe_kwin_scripting_blocking() -> Result<()> {
    let handle = std::thread::Builder::new()
        .name("kwin-probe".to_string())
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("Failed to build tokio runtime for KWin probe")?;
            rt.block_on(probe_kwin_scripting_async())
        })
        .context("Failed to spawn KWin probe thread")?;
    handle
        .join()
        .map_err(|_| anyhow!("KWin probe thread panicked"))?
}

/// Status of `org.kde.KWin.ScreenShot2` for `doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScreenShot2Status {
    Available,
    NotAuthorized(String),
    Unavailable(String),
    Error(String),
}

/// Probe `org.kde.KWin.ScreenShot2` using a tiny 1x1 `CaptureArea`.
pub(crate) async fn probe_screenshot2_status(conn: &zbus::Connection) -> ScreenShot2Status {
    match capture_with_screenshot2(conn, Some(Rect::new(0, 0, 1, 1))).await {
        Ok(_) => ScreenShot2Status::Available,
        Err(err) => {
            let msg = format!("{err:#}");
            let lower = msg.to_ascii_lowercase();
            if lower.contains("notauthorized") || lower.contains("not authorized") {
                ScreenShot2Status::NotAuthorized(msg)
            } else if is_screenshot2_fallback_error(&err) {
                ScreenShot2Status::Unavailable(msg)
            } else {
                ScreenShot2Status::Error(msg)
            }
        }
    }
}

/// Probe `org.kde.kglobalaccel` and return the number of decoded active global shortcuts.
pub(crate) async fn probe_kglobalaccel_status(conn: &zbus::Connection) -> Result<usize> {
    let bindings = query_kglobalaccel_bindings(conn).await?;
    Ok(bindings.len())
}

/// Look for an installed `.desktop` file authorizing `linux-desktop-mcp` for
/// `org.kde.KWin.ScreenShot2`.
pub(crate) fn desktop_file_authorized() -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(xdg).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));

    find_authorized_desktop_file(&dirs)
}

fn find_authorized_desktop_file(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join("linux-desktop-mcp.desktop");
        if is_authorized_desktop_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_authorized_desktop_file(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut has_iface = false;
    let mut has_exec = false;
    for line in text.lines() {
        let t = line.trim();
        if let Some(val) = t.strip_prefix("X-KDE-DBUS-Restricted-Interfaces=")
            && val.split(';').any(|v| v.trim() == SCREENSHOT2_IFACE)
        {
            has_iface = true;
        }
        if let Some(val) = t.strip_prefix("Exec=")
            && val.contains("linux-desktop-mcp")
        {
            has_exec = true;
        }
    }
    has_iface && has_exec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::uinput::{HandoverBindings, check_handover_keys_with_bindings};

    #[test]
    fn parses_recorded_kwin6_windows_json_and_desktop_rules() {
        let json = r#"[
            {
                "id": "{2cd9df9a-c513-4cf7-b30a-6dd5963f3fdf}",
                "pid": 83276,
                "resourceClass": "gtk3_app.py",
                "resourceName": "python3.14",
                "caption": "Signup",
                "x": 100.4,
                "y": 50.6,
                "width": 900,
                "height": 740,
                "desktops": [2],
                "onAllDesktops": false,
                "focused": true
            },
            {
                "id": "{e20bbc1e-5a84-4828-a7ed-90f0ac6b6949}",
                "pid": 83277,
                "resourceClass": "",
                "resourceName": "dolphin",
                "caption": "Pinned",
                "x": 0,
                "y": 0,
                "width": 640,
                "height": 480,
                "desktops": [1, 2],
                "onAllDesktops": true,
                "focused": false
            },
            {
                "id": "{multi-desk-1111}",
                "pid": 1234,
                "resourceClass": "konsole",
                "resourceName": "konsole",
                "caption": "Multi",
                "x": 0,
                "y": 0,
                "width": 500,
                "height": 400,
                "desktops": [3, 1, 3],
                "onAllDesktops": false,
                "focused": false
            },
            {
                "id": "{overlay-skip}",
                "pid": 99,
                "resourceClass": "linux-desktop-mcp",
                "resourceName": "linux-desktop-mcp",
                "caption": "",
                "x": 0,
                "y": 0,
                "width": 1600,
                "height": 6,
                "desktops": [1],
                "onAllDesktops": false,
                "focused": false
            },
            {
                "id": "{zero-size-skip}",
                "pid": 100,
                "resourceClass": "ghost",
                "resourceName": "ghost",
                "caption": "",
                "x": 0,
                "y": 0,
                "width": 0,
                "height": 400,
                "desktops": [1],
                "onAllDesktops": false,
                "focused": false
            },
            {
                "id": "{empty-desks}",
                "pid": 0,
                "resourceClass": "xwayland-app",
                "resourceName": "xwayland-app",
                "caption": "No desktop",
                "x": 10,
                "y": 20,
                "width": 300,
                "height": 200,
                "desktops": [],
                "onAllDesktops": false,
                "focused": false
            }
        ]"#;

        let wins = parse_kwin_windows_json(json).unwrap();
        assert_eq!(wins.len(), 4);

        assert_eq!(wins[0].id, "{2cd9df9a-c513-4cf7-b30a-6dd5963f3fdf}");
        assert_eq!(wins[0].class, "gtk3_app.py");
        assert_eq!(wins[0].title, "Signup");
        assert_eq!(wins[0].workspace, "2");
        assert_eq!(wins[0].rect, Rect::new(100, 51, 900, 740));
        assert!(wins[0].focused);
        assert_eq!(wins[0].pid, Some(83276));

        // onAllDesktops -> "all", fallback to resourceName
        assert_eq!(wins[1].class, "dolphin");
        assert_eq!(wins[1].workspace, "all");
        assert!(!wins[1].focused);

        // Multiple desktops -> sorted deduplicated "1,3" (so single-desktop allowlist refuses it)
        assert_eq!(wins[2].workspace, "1,3");

        // Empty desktops -> "all"; pid 0 -> None
        assert_eq!(wins[3].workspace, "all");
        assert_eq!(wins[3].pid, None);
    }

    #[test]
    fn parses_desktop_bounds_multi_monitor_negative_origin_and_fallback() {
        let multi = r#"{
            "screens": [
                { "x": -1280, "y": 0, "width": 1280, "height": 720 },
                { "x": 0, "y": -200, "width": 1600, "height": 900 }
            ],
            "virtualScreenGeometry": { "x": 0, "y": 0, "width": 100, "height": 100 }
        }"#;
        assert_eq!(
            parse_kwin_desktop_bounds_json(multi).unwrap(),
            Rect::new(-1280, -200, 2880, 920)
        );

        let fallback = r#"{
            "screens": [],
            "virtualScreenGeometry": { "x": 0, "y": 0, "width": 1920, "height": 1080 }
        }"#;
        assert_eq!(
            parse_kwin_desktop_bounds_json(fallback).unwrap(),
            Rect::new(0, 0, 1920, 1080)
        );

        assert!(
            parse_kwin_desktop_bounds_json(r#"{"screens":[],"virtualScreenGeometry":null}"#)
                .is_err()
        );
    }

    #[test]
    fn parses_visible_workspaces_and_cursor_pos() {
        // Two monitors on Desktop 1 -> deduplicated ["1"]
        assert_eq!(
            parse_kwin_visible_workspaces_json(r#"{"desktops":[1,1]}"#).unwrap(),
            vec!["1"]
        );
        // Per-screen desktops
        assert_eq!(
            parse_kwin_visible_workspaces_json(r#"{"desktops":[2,1,2]}"#).unwrap(),
            vec!["2", "1"]
        );
        assert!(parse_kwin_visible_workspaces_json(r#"{"desktops":[]}"#).is_err());

        assert_eq!(
            parse_kwin_cursor_pos_json(r#"{"x":812.4,"y":-15.6}"#).unwrap(),
            (812, -16)
        );
        assert!(parse_kwin_cursor_pos_json("null").is_err());
    }

    #[test]
    fn parses_kwin_window_events_and_skips_invalid() {
        let opened = parse_kwin_window_event(
            "opened",
            r#"{"id":"{abc}","resourceClass":"konsole","caption":"Shell","desktops":[2],"onAllDesktops":false}"#,
        )
        .unwrap();
        assert_eq!(opened.kind, WindowEventKind::Opened);
        assert_eq!(opened.window_id, "{abc}");
        assert_eq!(opened.workspace, "2");

        let closed = parse_kwin_window_event(
            "closed",
            r#"{"id":"{abc}","resourceClass":"konsole","caption":"","desktops":[],"onAllDesktops":true}"#,
        )
        .unwrap();
        assert_eq!(closed.kind, WindowEventKind::Closed);
        assert_eq!(closed.workspace, "all");

        assert!(parse_kwin_window_event("unknown", r#"{"id":"{abc}"}"#).is_none());
        assert!(
            parse_kwin_window_event(
                "focused",
                r#"{"id":"{abc}","resourceClass":"linux-desktop-mcp","caption":"","desktops":[1]}"#
            )
            .is_none()
        );
    }

    #[test]
    fn decodes_qt_keys_and_kglobalaccel_shortcuts_including_inactive_component() {
        // Recorded values from KWin 6.8.4 + standard Qt key codes:
        // Ctrl+Alt+T: 0x04000000 | 0x08000000 | 'T'(0x54) = 0x0C000054
        // Meta+Up: 0x10000000 | 0x01000013 = 0x11000013
        // Alt+F4: 0x08000000 | 0x01000033 = 0x09000033 (150994995 from real KWin probe!)
        // Alt+Shift+Tab: 0x08000000 | 0x02000000 | 0x01000001 = 0x0B000001 (184549377)
        // Alt+Backtab: 0x08000000 | 0x01000002 = 0x09000002
        let infos: Vec<KGlobalShortcutTuple> = vec![
            (
                "Window Close".into(),
                "Close Window".into(),
                "kwin".into(),
                "KWin".into(),
                "default".into(),
                "Default Context".into(),
                vec![150_994_995],
                vec![150_994_995],
            ),
            (
                "Walk Through Windows (Reverse)".into(),
                "Walk Through Windows (Reverse)".into(),
                "kwin".into(),
                "KWin".into(),
                "default".into(),
                "Default Context".into(),
                vec![184_549_377, 318_767_105],
                vec![184_549_377, 318_767_105],
            ),
            (
                "_launch".into(),
                "Konsole".into(),
                "org.kde.konsole.desktop".into(),
                "Konsole".into(),
                "default".into(),
                "Default Context".into(),
                vec![QT_MOD_CTRL | QT_MOD_ALT | ('T' as i32)],
                vec![QT_MOD_CTRL | QT_MOD_ALT | ('T' as i32)],
            ),
            (
                "Unbound Action".into(),
                "Unbound".into(),
                "kwin".into(),
                "KWin".into(),
                "default".into(),
                "Default Context".into(),
                vec![0],
                vec![],
            ),
            (
                "Volume Up".into(),
                "Volume Up".into(),
                "kmix".into(),
                "Audio Volume".into(),
                "default".into(),
                "Default Context".into(),
                vec![0x0100_0072], // Qt::Key_VolumeUp (skipped)
                vec![],
            ),
        ];

        let bindings = parse_kglobalaccel_shortcuts(&infos);
        // Ctrl+T must NOT have Shift set just because Qt stores 'T' as uppercase 0x54.
        let konsole = bindings
            .iter()
            .find(|b| b.description.contains("Konsole"))
            .expect("expected Konsole binding");
        assert_eq!(konsole.modmask, MOD_CTRL | MOD_ALT);
        assert_eq!(konsole.key, Some(Key::KEY_T));

        let close = bindings
            .iter()
            .find(|b| b.description.contains("Close Window"))
            .expect("expected Window Close binding");
        assert_eq!(close.modmask, MOD_ALT);
        assert_eq!(close.key, Some(Key::KEY_F4));

        // Backtab implies Shift+Tab.
        let (backtab_mods, backtab_key) = decode_qt_key(QT_MOD_ALT | 0x0100_0002).unwrap();
        assert_eq!(backtab_mods, MOD_ALT | MOD_SHIFT);
        assert_eq!(backtab_key, Key::KEY_TAB);

        // Enforce against handover check: Ctrl+Alt+T blocked, Ctrl+C allowed, LoadFailed closed.
        let live = HandoverBindings::Live(Arc::new(bindings));
        assert!(
            check_handover_keys_with_bindings(&["ctrl".into(), "alt".into(), "t".into()], &live)
                .is_err()
        );
        assert!(check_handover_keys_with_bindings(&["ctrl".into(), "c".into()], &live).is_ok());
        assert!(
            check_handover_keys_with_bindings(
                &["ctrl".into(), "c".into()],
                &HandoverBindings::LoadFailed("kglobalaccel unreachable".into())
            )
            .is_err()
        );
    }

    #[test]
    fn decodes_screenshot2_raw_formats_and_stride_padding() {
        let make_meta = |w: u32, h: u32, stride: u32, fmt: u32| {
            let mut m = HashMap::new();
            m.insert(
                "type".into(),
                OwnedValue::from(zbus::zvariant::Str::from("raw")),
            );
            m.insert("width".into(), OwnedValue::from(w));
            m.insert("height".into(), OwnedValue::from(h));
            m.insert("stride".into(), OwnedValue::from(stride));
            m.insert("format".into(), OwnedValue::from(fmt));
            m
        };

        // RGBX8888 (16) with 4 bytes of padding per row
        let raw_rgbx = vec![10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 0, 0];
        let img = decode_screenshot2_raw(&make_meta(2, 1, 12, QIMAGE_FORMAT_RGBX8888), &raw_rgbx)
            .unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(img.get_pixel(1, 0).0, [40, 50, 60]);

        // RGB32 (4) little-endian [B, G, R, X]
        let raw_rgb32 = vec![30, 20, 10, 255];
        let img =
            decode_screenshot2_raw(&make_meta(1, 1, 4, QIMAGE_FORMAT_RGB32), &raw_rgb32).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30]);

        // ARGB32 (5)
        let img =
            decode_screenshot2_raw(&make_meta(1, 1, 4, QIMAGE_FORMAT_ARGB32), &raw_rgb32).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30]);

        // ARGB32_Premultiplied (6) with alpha=128
        let raw_argb_pm = vec![10, 20, 30, 128];
        let img = decode_screenshot2_raw(
            &make_meta(1, 1, 4, QIMAGE_FORMAT_ARGB32_PREMULTIPLIED),
            &raw_argb_pm,
        )
        .unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [59, 39, 19]);

        // RGBA8888 (17)
        let raw_rgba = vec![11, 22, 33, 255];
        let img =
            decode_screenshot2_raw(&make_meta(1, 1, 4, QIMAGE_FORMAT_RGBA8888), &raw_rgba).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [11, 22, 33]);

        // RGBA8888_Premultiplied (18)
        let raw_rgba_pm = vec![30, 20, 10, 128];
        let img = decode_screenshot2_raw(
            &make_meta(1, 1, 4, QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED),
            &raw_rgba_pm,
        )
        .unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [59, 39, 19]);

        // RGB888 (13)
        let img =
            decode_screenshot2_raw(&make_meta(1, 1, 3, QIMAGE_FORMAT_RGB888), &[1, 2, 3]).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [1, 2, 3]);

        // BGR888 (29)
        let img =
            decode_screenshot2_raw(&make_meta(1, 1, 3, QIMAGE_FORMAT_BGR888), &[3, 2, 1]).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [1, 2, 3]);

        // Truncated buffer, bad stride, unknown format, non-raw type, oversized dim
        assert!(
            decode_screenshot2_raw(&make_meta(2, 1, 8, QIMAGE_FORMAT_RGBX8888), &[0; 7]).is_err()
        );
        assert!(
            decode_screenshot2_raw(&make_meta(2, 1, 4, QIMAGE_FORMAT_RGBX8888), &[0; 8]).is_err()
        );
        assert!(decode_screenshot2_raw(&make_meta(1, 1, 4, 99), &[0; 4]).is_err());
        assert!(
            decode_screenshot2_raw(&make_meta(20_000, 1, 80_000, QIMAGE_FORMAT_RGBX8888), &[])
                .is_err()
        );
        let mut png_meta = make_meta(1, 1, 4, QIMAGE_FORMAT_RGBX8888);
        png_meta.insert(
            "type".into(),
            OwnedValue::from(zbus::zvariant::Str::from("png")),
        );
        assert!(decode_screenshot2_raw(&png_meta, &[0; 4]).is_err());
    }

    #[test]
    fn screenshot2_fallback_only_for_auth_or_missing_interface() {
        let fallback_errs = [
            anyhow!("org.kde.KWin.ScreenShot2.Error.NotAuthorized: not allowed"),
            anyhow!("The process is not authorized to take a screenshot"),
            anyhow!("org.freedesktop.DBus.Error.ServiceUnknown: no service"),
            anyhow!("org.freedesktop.DBus.Error.UnknownInterface: no iface"),
            anyhow!("org.freedesktop.DBus.Error.UnknownMethod: no method"),
        ];
        for e in &fallback_errs {
            assert!(
                is_screenshot2_fallback_error(e),
                "expected fallback for {e}"
            );
        }

        let fatal_errs = [
            anyhow!("org.kde.KWin.ScreenShot2.Error.InvalidArea: bad rect"),
            anyhow!("org.kde.KWin.ScreenShot2.Error.InvalidWindow: gone"),
            anyhow!("org.kde.KWin.ScreenShot2.Error.Cancelled: cancelled"),
            anyhow!("org.kde.KWin.ScreenShot2.Error.FileDescriptor: invalid fd"),
            anyhow!("Timed out calling org.kde.KWin.ScreenShot2"),
            anyhow!("ScreenShot2 buffer truncated"),
        ];
        for e in &fatal_errs {
            assert!(
                !is_screenshot2_fallback_error(e),
                "must NOT fallback for {e}"
            );
        }

        // Structured zbus::Error::MethodError check
        let not_auth: anyhow::Error = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.kde.KWin.ScreenShot2.Error.NotAuthorized")
                .unwrap(),
            Some("denied".into()),
            zbus::message::Message::method_call("/", "Ping")
                .unwrap()
                .build(&())
                .unwrap(),
        )
        .into();
        assert!(is_screenshot2_fallback_error(&not_auth));

        let invalid_area: anyhow::Error = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.kde.KWin.ScreenShot2.Error.InvalidArea")
                .unwrap(),
            Some("bad area".into()),
            zbus::message::Message::method_call("/", "Ping")
                .unwrap()
                .build(&())
                .unwrap(),
        )
        .into();
        assert!(!is_screenshot2_fallback_error(&invalid_area));
    }

    #[test]
    fn builds_the_geometry_script() {
        assert_eq!(
            kwin_geometry_bindings(Some((-3, 4)), None),
            ["-3", "4", "", ""]
        );
        assert_eq!(
            kwin_geometry_bindings(None, Some((800, 600))),
            ["", "", "800", "600"]
        );
        let src = build_script_source(
            ":1.2",
            "t",
            &[("__WIN_ID", "{abc}"), ("__X", "-3")],
            SCRIPT_SET_GEOMETRY,
        )
        .unwrap();
        assert!(src.contains(r#"var __X = "-3";"#), "{src}");
        for needed in [
            "fullScreen",
            "frameGeometry =",
            "clientGeometry",
            "\"Reply\"",
        ] {
            assert!(src.contains(needed), "{needed}");
        }
    }

    #[test]
    fn builds_script_source_with_safe_json_escaping() {
        let src = build_script_source(
            ":1.42",
            "ldm_1_1",
            &[("__WIN_ID", "a\"b\n;alert(1)")],
            "/*body*/",
        )
        .unwrap();
        assert!(src.contains("var __SVC = \":1.42\";"));
        assert!(src.contains("var __WIN_ID = \"a\\\"b\\n;alert(1)\";"));
        assert!(src.ends_with("/*body*/"));
        assert!(build_script_source(":1.42", "t", &[("bad;id", "x")], "").is_err());
    }

    #[test]
    fn validates_desktop_file_authorization() {
        let dir = std::env::temp_dir().join(format!("ldm-desktop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("linux-desktop-mcp.desktop");
        std::fs::write(
            &file,
            "[Desktop Entry]\nExec=/usr/bin/linux-desktop-mcp\nX-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n",
        )
        .unwrap();
        assert_eq!(
            find_authorized_desktop_file(std::slice::from_ref(&dir)),
            Some(file.clone())
        );

        std::fs::write(&file, "[Desktop Entry]\nExec=/usr/bin/other\n").unwrap();
        assert_eq!(
            find_authorized_desktop_file(std::slice::from_ref(&dir)),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_window_id_and_workspace_inputs() {
        assert!(validate_kwin_window_id("{2cd9df9a-c513-4cf7-b30a-6dd5963f3fdf}").is_ok());
        assert!(validate_kwin_window_id("").is_err());
        assert!(validate_kwin_window_id("bad\nid").is_err());
        assert!(validate_kwin_workspace("2").is_ok());
        assert!(validate_kwin_workspace("Desktop 2").is_ok());
        assert!(validate_kwin_workspace("").is_err());
    }

    #[tokio::test]
    async fn daemon_enforces_kde_workspace_guard_all_desktops_and_hidden_capture() {
        use crate::mcp::{ClientSession, SharedDaemon};

        struct FakeKdeBackend {
            windows: Vec<WindowInfo>,
            visible: Vec<String>,
            bindings: Result<Option<Vec<CompositorBinding>>, String>,
        }

        #[async_trait]
        impl CompositorBackend for FakeKdeBackend {
            fn name(&self) -> &'static str {
                "kde"
            }
            async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
                Ok(self.windows.clone())
            }
            async fn focus_window(&self, _id: &str) -> Result<()> {
                Ok(())
            }
            async fn capture_screen(&self, _region: Option<Rect>) -> Result<RgbImage> {
                Ok(RgbImage::new(8, 8))
            }
            async fn desktop_bounds(&self) -> Result<Rect> {
                Ok(Rect::new(0, 0, 1600, 900))
            }
            async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
                Ok(Some(self.visible.clone()))
            }
            async fn key_bindings(&self) -> Result<Option<Vec<CompositorBinding>>> {
                match &self.bindings {
                    Ok(v) => Ok(v.clone()),
                    Err(e) => bail!("{e}"),
                }
            }
        }

        let windows = parse_kwin_windows_json(
            r#"[
                {"id":"{d1}","pid":10,"resourceClass":"konsole","caption":"User","x":0,"y":0,"width":500,"height":400,"desktops":[1],"onAllDesktops":false,"focused":true},
                {"id":"{d2}","pid":20,"resourceClass":"gtk3_app.py","caption":"Agent","x":0,"y":0,"width":500,"height":400,"desktops":[2],"onAllDesktops":false,"focused":false},
                {"id":"{all}","pid":30,"resourceClass":"yakuake","caption":"Pinned","x":0,"y":0,"width":500,"height":400,"desktops":[1,2],"onAllDesktops":true,"focused":false},
                {"id":"{multi}","pid":40,"resourceClass":"dolphin","caption":"Span","x":0,"y":0,"width":500,"height":400,"desktops":[1,2],"onAllDesktops":false,"focused":false}
            ]"#,
        )
        .unwrap();

        let daemon = SharedDaemon::with_backend(
            Box::new(FakeKdeBackend {
                windows,
                visible: vec!["1".into()],
                bindings: Ok(Some(vec![])),
            }),
            false,
        );
        daemon.set_allowed_workspaces(vec!["2".into()]);
        daemon.set_vision_only(true);
        let mut session = ClientSession::new(daemon.clone(), "kde-test");

        // Focus allowed window on Desktop 2 -> ok
        let ok_val = session
            .handle_request(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "desktop_focus",
                    "arguments": { "window_id": "{d2}" }
                }
            }))
            .await
            .unwrap();
        assert_ne!(ok_val["result"]["isError"], true, "{ok_val}");

        // Focus Desktop 1, pinned "all", and multi-desktop "1,2" -> all refused
        for (req_id, wid) in [(2, "{d1}"), (3, "{all}"), (4, "{multi}")] {
            let val = session
                .handle_request(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {
                        "name": "desktop_focus",
                        "arguments": { "window_id": wid }
                    }
                }))
                .await
                .unwrap();
            assert_eq!(
                val["result"]["isError"], true,
                "expected {wid} blocked: {val}"
            );
            let txt = val["result"]["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                txt.contains("Input blocked:") && txt.contains("allowed:"),
                "{wid}: {txt}"
            );
        }

        // Hidden-desktop screenshot on Desktop 2 must omit image
        let snap_val = session
            .handle_request(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "desktop_snapshot",
                    "arguments": { "window_id": "{d2}", "include_screenshot": true }
                }
            }))
            .await
            .unwrap();
        let has_img = snap_val["result"]["content"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["type"] == "image"));
        assert!(
            !has_img,
            "hidden Desktop 2 screenshot must be omitted: {snap_val}"
        );

        // Visible Desktop 1 screenshot succeeds and returns an image
        let vis_val = session
            .handle_request(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "desktop_snapshot",
                    "arguments": { "window_id": "{d1}", "include_screenshot": true }
                }
            }))
            .await
            .unwrap();
        let vis_has_img = vis_val["result"]["content"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["type"] == "image"));
        assert!(
            vis_has_img,
            "visible Desktop 1 screenshot must succeed: {vis_val}"
        );
    }

    #[test]
    fn callback_state_routes_out_of_order_tokens_and_ignores_stale_replies() {
        let state = CallbackState::new();
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        let mut g1 = PendingTokenGuard::insert(&state, "tok_1".into(), tx1);
        let mut g2 = PendingTokenGuard::insert(&state, "tok_2".into(), tx2);

        // Stale / unknown token is ignored cleanly.
        state.deliver_reply("tok_stale", "old".into());
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());

        // Out-of-order delivery routes strictly by token.
        state.deliver_reply("tok_2", "second".into());
        state.deliver_reply("tok_1", "first".into());
        g1.disarm();
        g2.disarm();

        assert_eq!(rx1.try_recv().unwrap(), "first");
        assert_eq!(rx2.try_recv().unwrap(), "second");

        // Duplicate late delivery after consumption does not panic.
        state.deliver_reply("tok_1", "duplicate".into());
    }
}
