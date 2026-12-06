use serde::{Deserialize, Serialize};

/// Axis-aligned rectangle in logical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Center point of the rectangle in screen coordinates.
    pub fn center(&self) -> (i32, i32) {
        (
            self.x + (self.width as i32) / 2,
            self.y + (self.height as i32) / 2,
        )
    }

    /// Returns `true` if the rectangle has non-zero area.
    pub fn is_non_empty(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    /// Format as a `grim -g` geometry string: `"{x},{y} {width}x{height}"`.
    pub fn to_grim_geometry(&self) -> String {
        format!("{},{} {}x{}", self.x, self.y, self.width, self.height)
    }
}

/// Normalized metadata for a top-level desktop window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// Backend-specific stable window identifier (e.g. Hyprland address `0x...`).
    pub id: String,
    /// Application class / app_id (e.g. `firefox`, `kitty`).
    pub class: String,
    /// Window title.
    pub title: String,
    /// Workspace name or number.
    pub workspace: String,
    /// Window bounding box in logical screen coordinates.
    pub rect: Rect,
    /// Whether this window currently has compositor focus.
    pub focused: bool,
    /// Process ID owning the window, if known.
    pub pid: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_center_and_grim_geometry() {
        let r = Rect::new(100, 200, 300, 400);
        assert_eq!(r.center(), (250, 400));
        assert!(r.is_non_empty());
        assert_eq!(r.to_grim_geometry(), "100,200 300x400");
    }

    #[test]
    fn empty_rect() {
        assert!(!Rect::new(0, 0, 0, 100).is_non_empty());
        assert!(!Rect::new(0, 0, 100, 0).is_non_empty());
    }
}
