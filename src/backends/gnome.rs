//! GNOME Shell backend.
//!
//! Mutter doesn't let other programs list or focus windows, so that part comes from our Shell
//! extension (`extension/gnome`), called over D-Bus. Screenshots and the desktop size come from the
//! portal backend and work without the extension.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use evdev::Key;
use image::RgbImage;
use serde::Deserialize;
use tokio::sync::OnceCell;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use zbus::zvariant::DynamicType;

use crate::backends::portal::PortalBackend;
use crate::backends::portal::futures_util_shim::NextMessage;
use crate::backends::{CompositorBackend, WindowEvent, WindowEventKind};
use crate::input::uinput::{
    CompositorBinding, MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER, parse_hyprland_key_name,
};
use crate::types::{Rect, WindowInfo};

pub const EXTENSION_UUID: &str = "linux-desktop-mcp@mayaskara25.github.io";
/// `API_VERSION` in `extension.js`.
pub const EXTENSION_API: u32 = 4;
/// First extension with `SetWindowGeometry`.
const GEOMETRY_API: u32 = 4;

pub(crate) const SHELL_BUS: &str = "org.gnome.Shell";
pub(crate) const EXT_PATH: &str = "/io/github/linux_desktop_mcp/Shell";
pub(crate) const EXT_IFACE: &str = "io.github.linux_desktop_mcp.Shell";
/// Longer than the extension's own wait for the overview to close.
const CALL_TIMEOUT: Duration = Duration::from_secs(4);

const MISSING: &str = "GNOME needs the linux-desktop-mcp Shell extension to list and focus windows: run `linux-desktop-mcp setup`, then log out and back in";

/// Why an extension call failed.
#[derive(Debug)]
enum CallError {
    /// The extension isn't installed, enabled or active (it is off on the lock screen).
    Missing,
    Other(anyhow::Error),
}

#[derive(Debug, Clone)]
pub struct GnomeBackend {
    portal: Arc<PortalBackend>,
    session: Arc<OnceCell<zbus::Connection>>,
    /// The extension has answered before. If it disappears after that, calls fail instead of
    /// reporting an empty desktop, so no guard decides on missing information.
    seen: Arc<AtomicBool>,
}

impl GnomeBackend {
    pub fn new() -> Self {
        Self {
            portal: Arc::new(PortalBackend::new("gnome-portal")),
            session: Arc::new(OnceCell::new()),
            seen: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Like [`Self::new`], and find out whether the extension is there. Safe inside and outside a
    /// tokio runtime.
    pub fn probed() -> Self {
        let backend = Self::new();
        let probe = std::thread::Builder::new()
            .name("gnome-probe".to_string())
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                rt.block_on(Self::new().extension_version()).ok().flatten()
            });
        let found = probe.ok().and_then(|h| h.join().ok()).flatten().is_some();
        backend.seen.store(found, Ordering::Relaxed);
        backend
    }

    async fn conn(&self) -> Result<&zbus::Connection> {
        self.session
            .get_or_try_init(|| async {
                tokio::time::timeout(CALL_TIMEOUT, zbus::Connection::session())
                    .await
                    .context("Timed out connecting to the session D-Bus")?
                    .context("Failed to connect to the session D-Bus")
            })
            .await
    }

    async fn call<B, R>(&self, method: &str, body: &B) -> std::result::Result<R, CallError>
    where
        B: serde::Serialize + DynamicType + Sync,
        R: serde::de::DeserializeOwned + zbus::zvariant::Type,
    {
        let conn = self.conn().await.map_err(CallError::Other)?;
        let reply = tokio::time::timeout(
            CALL_TIMEOUT,
            conn.call_method(Some(SHELL_BUS), EXT_PATH, Some(EXT_IFACE), method, body),
        )
        .await
        .map_err(|_| CallError::Other(anyhow!("Timed out calling GNOME Shell `{method}`")))?;
        let msg = match reply {
            Ok(msg) => msg,
            Err(zbus::Error::MethodError(name, detail, _)) => {
                return Err(if is_missing_error(name.as_str()) {
                    CallError::Missing
                } else {
                    let detail = detail.unwrap_or_else(|| name.to_string());
                    CallError::Other(anyhow!("GNOME Shell `{method}`: {detail}"))
                });
            }
            Err(err) => {
                return Err(CallError::Other(
                    anyhow!(err).context(format!("Failed calling GNOME Shell `{method}`")),
                ));
            }
        };
        self.seen.store(true, Ordering::Relaxed);
        msg.body()
            .deserialize()
            .with_context(|| format!("Unexpected reply from GNOME Shell `{method}`"))
            .map_err(CallError::Other)
    }

    /// `Ok(None)` when the extension was never there; an error when it has gone away.
    async fn query<B, R>(&self, method: &str, body: &B) -> Result<Option<R>>
    where
        B: serde::Serialize + DynamicType + Sync,
        R: serde::de::DeserializeOwned + zbus::zvariant::Type,
    {
        match self.call(method, body).await {
            Ok(r) => Ok(Some(r)),
            Err(CallError::Missing) if self.seen.load(Ordering::Relaxed) => bail!(
                "The linux-desktop-mcp GNOME Shell extension stopped answering (screen locked, or the extension was turned off)"
            ),
            Err(CallError::Missing) => Ok(None),
            Err(CallError::Other(err)) => Err(err),
        }
    }

    /// API version of the running extension, or `None` when it isn't active.
    pub(crate) async fn extension_version(&self) -> Result<Option<u32>> {
        self.query("GetVersion", &()).await
    }
}

impl Default for GnomeBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn is_missing_error(name: &str) -> bool {
    matches!(
        name.strip_prefix("org.freedesktop.DBus.Error."),
        Some(
            "UnknownObject"
                | "UnknownInterface"
                | "UnknownMethod"
                | "ServiceUnknown"
                | "NameHasNoOwner"
        )
    )
}

#[derive(Debug, Deserialize)]
struct ShellWindow {
    id: String,
    #[serde(default)]
    pid: Option<i32>,
    #[serde(default)]
    class: String,
    #[serde(default)]
    title: String,
    workspace: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    #[serde(default)]
    focused: bool,
}

fn parse_windows(json: &str) -> Result<Vec<WindowInfo>> {
    let items: Vec<ShellWindow> =
        serde_json::from_str(json).context("Failed to parse GNOME Shell windows")?;
    Ok(items
        .into_iter()
        .filter(|w| w.class != "linux-desktop-mcp")
        .filter_map(|w| {
            let width = u32::try_from(w.width).ok().filter(|&v| v > 0)?;
            let height = u32::try_from(w.height).ok().filter(|&v| v > 0)?;
            Some(WindowInfo {
                id: w.id,
                class: w.class,
                title: w.title,
                workspace: w.workspace,
                rect: Rect::new(w.x, w.y, width, height),
                focused: w.focused,
                pid: w.pid.filter(|&p| p > 0),
            })
        })
        .collect())
}

fn check_geometry_api(running: Option<u32>) -> Result<()> {
    match running {
        None => bail!(MISSING),
        Some(v) if v < GEOMETRY_API => bail!(
            "Moving and resizing windows needs a newer GNOME Shell extension (running: API {v}, needed: {GEOMETRY_API}): run `linux-desktop-mcp setup`, then log out and back in"
        ),
        Some(_) => Ok(()),
    }
}

/// Arguments of `SetWindowGeometry(id, move, x, y, resize, width, height)`.
fn geometry_call(
    window_id: &str,
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
) -> (&str, bool, i32, i32, bool, i32, i32) {
    let (x, y) = position.unwrap_or_default();
    let (w, h) = size.unwrap_or_default();
    (
        window_id.trim(),
        position.is_some(),
        x,
        y,
        size.is_some(),
        w as i32,
        h as i32,
    )
}

fn parse_event(kind: &str, json: &str) -> Option<WindowEvent> {
    let kind = match kind {
        "opened" => WindowEventKind::Opened,
        "closed" => WindowEventKind::Closed,
        "focused" => WindowEventKind::Focused,
        _ => return None,
    };
    let w: ShellWindow = serde_json::from_str(json).ok()?;
    if w.class == "linux-desktop-mcp" {
        return None;
    }
    Some(WindowEvent {
        kind,
        window_id: w.id,
        class: w.class,
        title: w.title,
        workspace: w.workspace,
    })
}

/// Parse a GTK accelerator such as `<Control><Alt>Delete`. `None` for keys the server can't press
/// (media keys, keycodes) and for "disabled".
fn parse_accelerator(accel: &str) -> Option<(u32, Key)> {
    let mut rest = accel.trim();
    let mut mods = 0;
    while let Some(tail) = rest.strip_prefix('<') {
        let (name, after) = tail.split_once('>')?;
        mods |= match name.to_ascii_lowercase().as_str() {
            "shift" | "shft" => MOD_SHIFT,
            "control" | "ctrl" | "ctl" | "primary" => MOD_CTRL,
            "alt" | "mod1" => MOD_ALT,
            "super" | "meta" | "hyper" | "mod4" => MOD_SUPER,
            _ => return None,
        };
        rest = after;
    }
    let key = match rest {
        // Mutter's name for the key above Tab.
        "Above_Tab" => "grave",
        "KP_Prior" => "prior",
        "KP_Next" => "next",
        "KP_Home" => "home",
        "KP_End" => "end",
        "KP_Up" => "up",
        "KP_Down" => "down",
        "KP_Left" => "left",
        "KP_Right" => "right",
        "KP_Delete" => "delete",
        "KP_Insert" => "insert",
        other => other,
    };
    let (key, implied) = parse_hyprland_key_name(key)?;
    Some((mods | implied, key))
}

fn parse_keybindings(raw: &[(String, Vec<String>)]) -> Vec<CompositorBinding> {
    raw.iter()
        .flat_map(|(name, accels)| accels.iter().map(move |a| (name, a)))
        .filter_map(|(name, accel)| {
            let (modmask, key) = parse_accelerator(accel)?;
            Some(CompositorBinding {
                modmask,
                key: Some(key),
                catch_all: false,
                description: name.clone(),
            })
        })
        .collect()
}

/// Crop a logical `region` out of a screenshot of the whole desktop (`bounds`), which has more
/// pixels than logical units on a scaled monitor.
fn crop_logical(img: &RgbImage, bounds: Rect, region: Rect) -> Result<RgbImage> {
    let part = region.intersect(bounds).ok_or_else(|| {
        anyhow!("Capture region {region:?} lies outside the desktop ({bounds:?})")
    })?;
    let (w, h) = img.dimensions();
    let sx = f64::from(w) / f64::from(bounds.width);
    let sy = f64::from(h) / f64::from(bounds.height);
    let px = |v: i32, origin: i32, s: f64, max: u32| {
        ((f64::from(v) - f64::from(origin)) * s)
            .round()
            .clamp(0.0, f64::from(max)) as u32
    };
    let x0 = px(part.x, bounds.x, sx, w);
    let y0 = px(part.y, bounds.y, sy, h);
    let x1 = px(part.x + part.width as i32, bounds.x, sx, w);
    let y1 = px(part.y + part.height as i32, bounds.y, sy, h);
    if x1 <= x0 || y1 <= y0 {
        bail!("Capture region {region:?} is empty");
    }
    Ok(image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image())
}

#[async_trait]
impl CompositorBackend for GnomeBackend {
    fn name(&self) -> &'static str {
        "gnome"
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        // Without the extension AT-SPI still finds the apps (`window_id: "all"`).
        match self.query::<_, String>("ListWindows", &()).await? {
            Some(json) => parse_windows(&json),
            None => Ok(Vec::new()),
        }
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        self.query::<_, ()>("FocusWindow", &(window_id.trim(),))
            .await?
            .context(MISSING)
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        let img = self.portal.capture_screen(None).await?;
        match region {
            Some(r) => crop_logical(&img, self.portal.desktop_bounds().await?, r),
            None => Ok(img),
        }
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        self.portal.desktop_bounds().await
    }

    async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
        self.query("GetWorkspaces", &()).await
    }

    async fn move_window_to_workspace(&self, window_id: &str, workspace: &str) -> Result<bool> {
        Ok(self
            .query::<_, ()>("MoveWindow", &(window_id.trim(), workspace.trim()))
            .await?
            .is_some())
    }

    async fn set_window_geometry(
        &self,
        window_id: &str,
        position: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
    ) -> Result<Option<String>> {
        check_geometry_api(self.extension_version().await?)?;
        let state: String = self
            .query(
                "SetWindowGeometry",
                &geometry_call(window_id, position, size),
            )
            .await?
            .context(MISSING)?;
        Ok((!state.is_empty()).then(|| format!("the window is {state}")))
    }

    async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        self.query("GetPointer", &()).await
    }

    async fn key_bindings(&self) -> Result<Option<Vec<CompositorBinding>>> {
        let raw: Option<Vec<(String, Vec<String>)>> = self.query("GetKeybindings", &()).await?;
        Ok(raw.map(|r| parse_keybindings(&r)))
    }

    fn supports_window_events(&self) -> bool {
        self.seen.load(Ordering::Relaxed)
    }

    async fn subscribe_window_events(
        &self,
        tx: UnboundedSender<WindowEvent>,
    ) -> Result<Option<JoinHandle<()>>> {
        if self.extension_version().await?.is_none() {
            return Ok(None);
        }
        let conn = self.conn().await?.clone();
        // The rule names the bus name, not its owner, so it survives a Shell restart.
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(SHELL_BUS)?
            .path(EXT_PATH)?
            .interface(EXT_IFACE)?
            .member("WindowEvent")?
            .build();
        let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, Some(64)).await?;
        Ok(Some(tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    _ = tx.closed() => break,
                    msg = stream.next_msg() => msg,
                };
                let Some(msg) = msg else { break };
                let Ok(msg) = msg else { continue };
                if let Ok((kind, json)) = msg.body().deserialize::<(String, String)>()
                    && let Some(event) = parse_event(&kind, &json)
                    && tx.send(event).is_err()
                {
                    break;
                }
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Recorded from GNOME Shell 51.2.
    const WINDOWS: &str = r#"[
        {"id":"2663600157","pid":1198078,"class":"gtk3_app.py","title":"Signup","workspace":"2","x":324,"y":75,"width":952,"height":789,"focused":false},
        {"id":"2663600158","pid":1198079,"class":"dev.mcptest.gtk4form","title":"Signup","workspace":"all","x":336,"y":104,"width":928,"height":729,"focused":true},
        {"id":"3","pid":0,"class":"starting","title":"","workspace":"1","x":0,"y":0,"width":0,"height":0,"focused":false}
    ]"#;

    #[test]
    fn parses_windows_and_skips_unmapped_ones() {
        let w = parse_windows(WINDOWS).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].id, "2663600157");
        assert_eq!(w[0].rect, Rect::new(324, 75, 952, 789));
        assert_eq!((w[0].workspace.as_str(), w[0].focused), ("2", false));
        assert_eq!((w[1].workspace.as_str(), w[1].focused), ("all", true));
        assert!(parse_windows("{}").is_err());
    }

    #[test]
    fn parses_events_without_a_focused_field() {
        let json = r#"{"id":"7","pid":1,"class":"kgx","title":"Console","workspace":"1","x":0,"y":0,"width":10,"height":10}"#;
        let e = parse_event("opened", json).unwrap();
        assert_eq!((e.kind, e.class.as_str()), (WindowEventKind::Opened, "kgx"));
        assert!(parse_event("resized", json).is_none());
        assert!(parse_event("opened", "nope").is_none());
    }

    #[test]
    fn parses_gnome_accelerators() {
        assert_eq!(
            parse_accelerator("<Primary><Alt>F1"),
            Some((MOD_CTRL | MOD_ALT, Key::KEY_F1))
        );
        assert_eq!(
            parse_accelerator("<Ctrl><Shift><Alt>R"),
            Some((MOD_CTRL | MOD_SHIFT | MOD_ALT, Key::KEY_R))
        );
        assert_eq!(
            parse_accelerator("<Alt>Above_Tab"),
            Some((MOD_ALT, Key::KEY_GRAVE))
        );
        assert_eq!(
            parse_accelerator("<Super>KP_Prior"),
            Some((MOD_SUPER, Key::KEY_PAGEUP))
        );
        assert_eq!(parse_accelerator("Print"), Some((0, Key::KEY_SYSRQ)));
        assert_eq!(parse_accelerator("XF86AudioMute"), None);
        assert_eq!(parse_accelerator(""), None);
        assert_eq!(parse_accelerator("<Alt"), None);
        let b = parse_keybindings(&[(
            "close".into(),
            vec!["<Alt>F4".into(), String::new(), "XF86Close".into()],
        )]);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].description, "close");
    }

    #[test]
    fn crops_scaled_and_offset_desktops() {
        // 200% monitor at x = -100: 100x50 logical, 200x100 pixels.
        let img = RgbImage::from_fn(200, 100, |x, y| image::Rgb([x as u8, y as u8, 0]));
        let bounds = Rect::new(-100, 0, 100, 50);
        let out = crop_logical(&img, bounds, Rect::new(-90, 5, 20, 10)).unwrap();
        assert_eq!(out.dimensions(), (40, 20));
        assert_eq!(out.get_pixel(0, 0).0, [20, 10, 0]);
        // Partly outside: clipped. Fully outside: an error.
        let out = crop_logical(&img, bounds, Rect::new(-110, 0, 20, 10)).unwrap();
        assert_eq!(out.dimensions(), (20, 20));
        assert!(crop_logical(&img, bounds, Rect::new(10, 0, 5, 5)).is_err());
    }

    #[test]
    fn geometry_needs_the_new_extension_and_sends_only_what_was_given() {
        assert!(check_geometry_api(Some(4)).is_ok());
        let old = check_geometry_api(Some(3)).unwrap_err().to_string();
        assert!(
            old.contains("linux-desktop-mcp setup") && old.contains("log out"),
            "{old}"
        );
        assert!(check_geometry_api(None).is_err());
        assert_eq!(
            geometry_call(" 7 ", Some((-10, 5)), None),
            ("7", true, -10, 5, false, 0, 0)
        );
        assert_eq!(
            geometry_call("7", None, Some((800, 600))),
            ("7", false, 0, 0, true, 800, 600)
        );
    }

    #[test]
    fn only_dbus_lookup_errors_mean_missing() {
        assert!(is_missing_error("org.freedesktop.DBus.Error.UnknownMethod"));
        assert!(!is_missing_error("org.freedesktop.DBus.Error.NoReply"));
        assert!(!is_missing_error("io.github.linux_desktop_mcp.Error"));
    }
}
