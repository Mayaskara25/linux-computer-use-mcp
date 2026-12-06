pub mod hyprland;
pub mod portal;
pub mod wlroots;
pub mod x11;

use std::env;
use std::fmt;

use anyhow::{Result, bail};
use async_trait::async_trait;
use image::RgbaImage;

use crate::types::{Rect, WindowInfo};

/// Minimal pluggable compositor adapter trait.
///
/// Keeping this trait small makes it straightforward to add new backends
/// (Sway/wlroots, GNOME/KDE xdg-desktop-portal, X11/Xvfb) without touching
/// the core engine or MCP layer.
#[async_trait]
pub trait CompositorBackend: Send + Sync {
    fn name(&self) -> &'static str;
    async fn list_windows(&self) -> Result<Vec<WindowInfo>>;
    async fn focus_window(&self, window_id: &str) -> Result<()>;
    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbaImage>;
    /// Bounding rectangle of the active virtual desktop across all enabled monitors.
    /// Preserves `(x, y)` origin so multi-monitor layouts with negative coordinates
    /// map accurately to `/dev/uinput` `ABS_X`/`ABS_Y`.
    async fn desktop_bounds(&self) -> Result<Rect>;
    async fn screen_size(&self) -> Result<(u32, u32)> {
        let bounds = self.desktop_bounds().await?;
        Ok((bounds.width, bounds.height))
    }
}

/// Detected desktop compositor / display server environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositorKind {
    Hyprland,
    Sway,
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
            Self::Sway => write!(f, "Sway (Wayland)"),
            Self::Gnome => write!(f, "GNOME / Mutter"),
            Self::Kde => write!(f, "KDE / KWin"),
            Self::WaylandOther(name) => write!(f, "Wayland ({name})"),
            Self::X11 => write!(f, "X11"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Detect the active desktop compositor from standard session environment variables.
pub fn detect_compositor() -> CompositorKind {
    let xdg_desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let xdg_lower = xdg_desktop.to_ascii_lowercase();

    if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() || xdg_lower.contains("hyprland") {
        return CompositorKind::Hyprland;
    }
    if env::var_os("SWAYSOCK").is_some() || xdg_lower.contains("sway") {
        return CompositorKind::Sway;
    }
    if xdg_lower.contains("gnome") {
        return CompositorKind::Gnome;
    }
    if xdg_lower.contains("kde") || xdg_lower.contains("plasma") {
        return CompositorKind::Kde;
    }
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        let label = if xdg_desktop.is_empty() {
            "generic".to_string()
        } else {
            xdg_desktop
        };
        return CompositorKind::WaylandOther(label);
    }
    if env::var_os("DISPLAY").is_some() {
        return CompositorKind::X11;
    }
    CompositorKind::Unknown
}

/// Instantiate the appropriate compositor backend for the current session.
pub fn detect_backend() -> Result<Box<dyn CompositorBackend>> {
    match detect_compositor() {
        CompositorKind::Hyprland => Ok(Box::new(hyprland::HyprlandBackend::from_env()?)),
        CompositorKind::Sway => Ok(Box::new(wlroots::SwayBackend::new())),
        CompositorKind::Gnome => Ok(Box::new(portal::PortalBackend::new("gnome-portal"))),
        CompositorKind::Kde => Ok(Box::new(portal::PortalBackend::new("kde-portal"))),
        CompositorKind::X11 => Ok(Box::new(x11::X11Backend::new())),
        other => bail!(
            "Compositor `{other}` has no built-in adapter yet (supported: Hyprland, Sway, GNOME/KDE portal, X11). \
             See CONTRIBUTING.md to add an adapter in ~60 lines."
        ),
    }
}
