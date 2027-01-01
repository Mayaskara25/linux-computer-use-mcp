pub mod ferron;
pub mod gnome;
pub mod hyprland;
pub mod kde;
pub mod portal;
pub mod wlroots;
pub mod x11;

use std::env;
use std::fmt;

use anyhow::{Result, bail};
use async_trait::async_trait;
use image::RgbImage;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::input::uinput::CompositorBinding;
use crate::types::{Rect, WindowInfo};

/// Kind of compositor window lifecycle/focus event streamed to `desktop/subscribe` clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowEventKind {
    Opened,
    Closed,
    Focused,
}

impl WindowEventKind {
    /// Wire `type` field under the `window` event topic (`docs/PROTOCOL.md` §5).
    pub fn as_event_type(self) -> &'static str {
        match self {
            Self::Opened => "window.opened",
            Self::Closed => "window.closed",
            Self::Focused => "window.focused",
        }
    }
}

/// Compositor window event (`window.opened`, `window.closed`, `window.focused`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowEvent {
    pub kind: WindowEventKind,
    pub window_id: String,
    pub class: String,
    pub title: String,
    pub workspace: String,
}

/// Minimal pluggable compositor adapter trait.
///
/// Keeping this trait small makes it straightforward to add new backends
/// (Sway/wlroots, GNOME/KDE xdg-desktop-portal, X11/Xvfb) without touching
/// the core engine or MCP layer.
#[async_trait]
pub trait CompositorBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// Whether this is the server's own virtual screen: nobody else uses it, so there is no user to
    /// interrupt, ask or give focus back to.
    fn is_virtual_screen(&self) -> bool {
        false
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>>;
    async fn focus_window(&self, window_id: &str) -> Result<()>;
    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage>;
    /// Capture the screen with an optional downscale hint (`0.05 < scale < 0.999`).
    /// Backends that support native compositor-side scaling (e.g. `grim -s`) override this
    /// to avoid transferring and decoding full-resolution frames.
    async fn capture_screen_scaled(
        &self,
        region: Option<Rect>,
        scale_hint: Option<f64>,
    ) -> Result<RgbImage> {
        let _ = scale_hint;
        self.capture_screen(region).await
    }
    /// Bounding rectangle of the active virtual desktop across all enabled monitors.
    /// Preserves `(x, y)` origin so multi-monitor layouts with negative coordinates
    /// map accurately to `/dev/uinput` `ABS_X`/`ABS_Y`.
    async fn desktop_bounds(&self) -> Result<Rect>;
    /// Names of the workspaces currently shown on some monitor, or `None` if the backend can't
    /// tell. Pixel captures "of a window" are only meaningful when its workspace is visible;
    /// otherwise the screen shows something else at that position.
    async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
        Ok(None)
    }
    /// Move a window to `workspace` without switching the user's view. `Ok(false)` when the
    /// backend can't (the default).
    async fn move_window_to_workspace(&self, _window_id: &str, _workspace: &str) -> Result<bool> {
        Ok(false)
    }
    /// Move and/or resize a window without focusing it, in the coordinates of `list_windows`.
    /// Fullscreen windows are refused. Returns why the geometry may not be taken as asked, if known.
    async fn set_window_geometry(
        &self,
        _window_id: &str,
        _position: Option<(i32, i32)>,
        _size: Option<(u32, u32)>,
    ) -> Result<Option<String>> {
        bail!(
            "Moving and resizing windows is not supported on this desktop ({})",
            self.name()
        )
    }
    /// Current logical cursor coordinates `(x, y)`, or `None` if the backend cannot query it.
    async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        Ok(None)
    }
    /// Live compositor keyboard bindings that act outside the focused window, or `Ok(None)` when
    /// this backend cannot enumerate bindings (handover then uses the static safety denylist).
    /// Returning `Err(_)` signals that the backend *does* support reading bindings but failed,
    /// causing handover key checks to fail closed.
    async fn key_bindings(&self) -> Result<Option<Vec<CompositorBinding>>> {
        Ok(None)
    }
    async fn screen_size(&self) -> Result<(u32, u32)> {
        let bounds = self.desktop_bounds().await?;
        Ok((bounds.width, bounds.height))
    }
    /// Whether this backend can stream live window events (`window.opened` / `window.closed` /
    /// `window.focused`).
    fn supports_window_events(&self) -> bool {
        false
    }
    /// Start streaming compositor window events into `tx`. Returns `Ok(None)` when unsupported.
    /// Aborting the returned handle stops the background reader cleanly.
    async fn subscribe_window_events(
        &self,
        _tx: UnboundedSender<WindowEvent>,
    ) -> Result<Option<JoinHandle<()>>> {
        Ok(None)
    }
}

/// Detected desktop compositor / display server environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositorKind {
    Hyprland,
    Sway,
    Ferron,
    Gnome,
    Kde,
    WaylandOther(String),
    X11,
    Unknown,
}

impl fmt::Display for CompositorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hyprland => write!(f, "Hyprland (Wayland)"),
            Self::Ferron => write!(f, "Ferron (Wayland)"),
            Self::Sway => write!(f, "Sway (Wayland)"),
            Self::Gnome => write!(f, "GNOME / Mutter"),
            Self::Kde => write!(f, "KDE / KWin"),
            Self::WaylandOther(name) => write!(f, "Wayland ({name})"),
            Self::X11 => write!(f, "X11"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

fn non_empty_env(key: &str) -> bool {
    env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn detect_compositor_from(
    xdg_desktop: &str,
    has_hyprland_sig: bool,
    has_swaysock: bool,
    has_wayland: bool,
    has_display: bool,
) -> CompositorKind {
    let xdg_lower = xdg_desktop.to_ascii_lowercase();

    if has_hyprland_sig || (has_wayland && xdg_lower.contains("hyprland")) {
        return CompositorKind::Hyprland;
    }
    if has_swaysock || (has_wayland && xdg_lower.contains("sway")) {
        return CompositorKind::Sway;
    }
    if has_wayland {
        if xdg_lower.split(':').any(|part| part == "ferron") {
            return CompositorKind::Ferron;
        }
        if xdg_lower.contains("gnome") {
            return CompositorKind::Gnome;
        }
        if xdg_lower.contains("kde") || xdg_lower.contains("plasma") {
            return CompositorKind::Kde;
        }
        let label = if xdg_desktop.is_empty() {
            "generic".to_string()
        } else {
            xdg_desktop.to_string()
        };
        return CompositorKind::WaylandOther(label);
    }
    if has_display {
        return CompositorKind::X11;
    }
    if xdg_lower.contains("hyprland") {
        return CompositorKind::Hyprland;
    }
    if xdg_lower.contains("sway") {
        return CompositorKind::Sway;
    }
    CompositorKind::Unknown
}

/// Detect the active desktop compositor from standard session environment variables.
pub fn detect_compositor() -> CompositorKind {
    let xdg_desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    detect_compositor_from(
        &xdg_desktop,
        non_empty_env("HYPRLAND_INSTANCE_SIGNATURE"),
        non_empty_env("SWAYSOCK"),
        non_empty_env("WAYLAND_DISPLAY"),
        non_empty_env("DISPLAY"),
    )
}

fn select_kde_backend_from_probe(probe: Result<()>) -> Box<dyn CompositorBackend> {
    match probe {
        Ok(()) => Box::new(kde::KdeBackend::new()),
        Err(err) => {
            eprintln!(
                "linux-desktop-mcp: KWin scripting unreachable ({err:#}); falling back to kde-portal (no window list/focus)"
            );
            Box::new(portal::PortalBackend::new("kde-portal"))
        }
    }
}

/// Instantiate the appropriate compositor backend for the current session.
pub fn detect_backend() -> Result<Box<dyn CompositorBackend>> {
    if let Some(env) = crate::screen::active() {
        return Ok(Box::new(wlroots::SwayBackend::for_screen(env)));
    }
    match detect_compositor() {
        CompositorKind::Hyprland => Ok(Box::new(hyprland::HyprlandBackend::from_env()?)),
        CompositorKind::Ferron => Ok(Box::new(ferron::FerronBackend::from_env()?)),
        CompositorKind::Sway => Ok(Box::new(wlroots::SwayBackend::new())),
        CompositorKind::Gnome => Ok(Box::new(gnome::GnomeBackend::probed())),
        CompositorKind::Kde => Ok(select_kde_backend_from_probe(
            kde::probe_kwin_scripting_blocking(),
        )),
        CompositorKind::X11 => Ok(Box::new(x11::X11Backend::new())),
        other => bail!(
            "Compositor `{other}` has no built-in adapter yet (supported: Hyprland, Sway, Ferron, KDE/KWin, GNOME, X11). \
             See CONTRIBUTING.md to add an adapter in ~60 lines."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_gnome_and_kde_on_x11_and_xvfb_as_x11() {
        assert_eq!(
            detect_compositor_from("Ferron:GNOME", false, false, true, true),
            CompositorKind::Ferron
        );
        // GNOME X11 / Xvfb: XDG_CURRENT_DESKTOP=GNOME, WAYLAND_DISPLAY unset/empty, DISPLAY set
        assert_eq!(
            detect_compositor_from("ubuntu:GNOME", false, false, false, true),
            CompositorKind::X11
        );
        assert_eq!(
            detect_compositor_from("KDE", false, false, false, true),
            CompositorKind::X11
        );
        // GNOME / KDE Wayland: WAYLAND_DISPLAY set (even when DISPLAY is also set for XWayland)
        assert_eq!(
            detect_compositor_from("ubuntu:GNOME", false, false, true, true),
            CompositorKind::Gnome
        );
        assert_eq!(
            detect_compositor_from("KDE", false, false, true, true),
            CompositorKind::Kde
        );
    }

    #[test]
    fn selects_kde_backend_on_probe_ok_and_portal_on_err() {
        assert_eq!(select_kde_backend_from_probe(Ok(())).name(), "kde");
        assert_eq!(
            select_kde_backend_from_probe(Err(anyhow::anyhow!("no kwin"))).name(),
            "kde-portal"
        );
    }

    #[test]
    fn detects_hyprland_sway_wayland_other_and_unknown() {
        assert_eq!(
            detect_compositor_from("", true, false, true, false),
            CompositorKind::Hyprland
        );
        assert_eq!(
            detect_compositor_from("Hyprland", false, false, true, false),
            CompositorKind::Hyprland
        );
        assert_eq!(
            detect_compositor_from("", false, true, true, false),
            CompositorKind::Sway
        );
        assert_eq!(
            detect_compositor_from("niri", false, false, true, false),
            CompositorKind::WaylandOther("niri".to_string())
        );
        assert_eq!(
            detect_compositor_from("", false, false, true, false),
            CompositorKind::WaylandOther("generic".to_string())
        );
        assert_eq!(
            detect_compositor_from("", false, false, false, false),
            CompositorKind::Unknown
        );
    }
}
