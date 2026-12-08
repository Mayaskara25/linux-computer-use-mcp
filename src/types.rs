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

    /// Center point of the rectangle in screen coordinates (overflow-safe).
    pub fn center(&self) -> (i32, i32) {
        let half_w = (self.width / 2).min(i32::MAX as u32) as i32;
        let half_h = (self.height / 2).min(i32::MAX as u32) as i32;
        (self.x.saturating_add(half_w), self.y.saturating_add(half_h))
    }

    /// Returns `true` if logical point `(px, py)` lies inside `[x, x+width) x [y, y+height)`.
    pub fn contains(&self, px: i32, py: i32) -> bool {
        if !self.is_non_empty() {
            return false;
        }
        let x0 = i64::from(self.x);
        let y0 = i64::from(self.y);
        let x1 = x0 + i64::from(self.width);
        let y1 = y0 + i64::from(self.height);
        let px = i64::from(px);
        let py = i64::from(py);
        px >= x0 && px < x1 && py >= y0 && py < y1
    }

    /// Intersection of two rectangles, or `None` if disjoint/empty.
    pub fn intersect(&self, other: Rect) -> Option<Rect> {
        let x0 = i64::from(self.x).max(i64::from(other.x));
        let y0 = i64::from(self.y).max(i64::from(other.y));
        let x1 = (i64::from(self.x) + i64::from(self.width))
            .min(i64::from(other.x) + i64::from(other.width));
        let y1 = (i64::from(self.y) + i64::from(self.height))
            .min(i64::from(other.y) + i64::from(other.height));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let x = i32::try_from(x0).ok()?;
        let y = i32::try_from(y0).ok()?;
        let w = u32::try_from(x1 - x0).ok()?;
        let h = u32::try_from(y1 - y0).ok()?;
        Some(Rect::new(x, y, w, h))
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
        assert!(!Rect::new(0, 0, 0, 100).contains(0, 0));
    }

    #[test]
    fn rect_center_saturates_and_contains_intersects() {
        let huge = Rect::new(10, 20, u32::MAX, u32::MAX);
        assert_eq!(huge.center(), (i32::MAX, i32::MAX));

        let a = Rect::new(-100, 0, 300, 200);
        let b = Rect::new(0, 0, 1920, 1080);
        assert_eq!(a.intersect(b), Some(Rect::new(0, 0, 200, 200)));
        assert!(a.contains(-100, 0));
        assert!(!a.contains(200, 0));
    }
}
