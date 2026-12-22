//! Where the status badge goes: decided at runtime from the real layout, then kept.
//!
//! The first free spot in [`Spot::ORDER`] wins, so the same layout always gives the same spot. A
//! spot is given up only when another program's panel or notification actually shows up there; that
//! is remembered per screen in `badge.json` until the screen's layout (size, reserved bars) changes.
//! `linux-desktop-mcp badge <spot>` overrides all of it. Layout details come from Hyprland's IPC;
//! elsewhere the default spot is used.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Height of the badge that fits inside the gap around windows, where it covers nothing.
pub const SLIM_HEIGHT: u32 = 18;
/// Distance from the screen edge when there is no gap to sit in.
const MARGIN: i32 = 12;
/// Our own layer-shell namespaces start with this.
const OWN_NAMESPACE: &str = "linux-desktop-mcp";

type RectI = (i32, i32, i32, i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Spot {
    Top,
    Bottom,
    BottomLeft,
    TopLeft,
    BottomRight,
    TopRight,
}

impl Spot {
    /// Top middle is easy to follow and holds the fewest controls; the top corners come late
    /// (close buttons, menus), the top right last (most notifications).
    pub const ORDER: [Self; 6] = [
        Self::Top,
        Self::Bottom,
        Self::BottomLeft,
        Self::TopLeft,
        Self::BottomRight,
        Self::TopRight,
    ];

    pub fn is_top(self) -> bool {
        matches!(self, Self::Top | Self::TopLeft | Self::TopRight)
    }

    pub fn is_left(self) -> bool {
        matches!(self, Self::TopLeft | Self::BottomLeft)
    }

    pub fn is_right(self) -> bool {
        matches!(self, Self::TopRight | Self::BottomRight)
    }
}

/// One screen as the compositor lays it out, in logical pixels relative to its top-left corner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub size: (i32, i32),
    /// Space bars reserve: left, top, right, bottom.
    pub reserved: [i32; 4],
    /// Gap between windows and the screen edge: top, bottom.
    pub gaps: (i32, i32),
    /// Other programs' panels and notifications above the windows.
    pub blockers: Vec<RectI>,
}

/// `general:gaps_out` as CSS shorthand ("20", "10 20", "5 10 15 20") to (top, bottom).
fn parse_gaps(css: &str) -> (i32, i32) {
    let v: Vec<i32> = css
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    let top = v.first().copied().unwrap_or(0);
    (top, v.get(2).copied().unwrap_or(top))
}

impl Layout {
    /// Read one output from Hyprland's `monitors`, `layers` and `getoption general:gaps_out` JSON.
    pub fn from_hyprland(output: &str, monitors: &str, layers: &str, gaps: &str) -> Option<Self> {
        let monitors: Value = serde_json::from_str(monitors).ok()?;
        let m = monitors
            .as_array()?
            .iter()
            .find(|m| m["name"].as_str() == Some(output))?;
        let int = |v: &Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
        let scale = m["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
        let logical = |v: &Value| Some((f64::from(int(v)?) / scale).round() as i32);
        let (mut w, mut h) = (logical(&m["width"])?, logical(&m["height"])?);
        if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        let mut reserved = [0; 4];
        for (i, r) in reserved.iter_mut().enumerate() {
            *r = int(&m["reserved"][i]).unwrap_or(0);
        }
        let (ox, oy) = (int(&m["x"])?, int(&m["y"])?);
        let layers: Value = serde_json::from_str(layers).unwrap_or_default();
        let blockers = ["2", "3"]
            .iter()
            .filter_map(|level| layers[output]["levels"][level].as_array())
            .flatten()
            .filter(|l| {
                !l["namespace"]
                    .as_str()
                    .is_some_and(|n| n.starts_with(OWN_NAMESPACE))
            })
            .filter_map(|l| {
                Some((
                    int(&l["x"])? - ox,
                    int(&l["y"])? - oy,
                    int(&l["w"])?,
                    int(&l["h"])?,
                ))
            })
            // Shells keep a transparent full-screen surface; launchers cover everything briefly.
            .filter(|r| r.2 * 10 < w * 9 || r.3 * 10 < h * 9)
            .collect();
        let gaps: Value = serde_json::from_str(gaps).unwrap_or_default();
        let css = ["css", "custom"].iter().find_map(|k| gaps[k].as_str());
        Some(Self {
            size: (w, h),
            reserved,
            gaps: parse_gaps(css.unwrap_or("")),
            blockers,
        })
    }

    /// What has to stay the same for a remembered choice to stay valid.
    fn signature(&self) -> String {
        let [l, t, r, b] = self.reserved;
        format!("{}x{} {l},{t},{r},{b}", self.size.0, self.size.1)
    }

    pub fn fits_gap(&self, spot: Spot) -> bool {
        let gap = if spot.is_top() {
            self.gaps.0
        } else {
            self.gaps.1
        };
        gap >= SLIM_HEIGHT as i32
    }

    /// Margin from the usable area's edge for a badge that is `slim` or not.
    pub fn margin(&self, spot: Spot, slim: bool) -> i32 {
        let gap = if spot.is_top() {
            self.gaps.0
        } else {
            self.gaps.1
        };
        if slim {
            (gap - SLIM_HEIGHT as i32) / 2
        } else {
            MARGIN
        }
    }

    pub fn badge_rect(&self, spot: Spot, size: (u32, u32), slim: bool) -> RectI {
        let (w, h) = (size.0 as i32, size.1 as i32);
        let [l, t, r, b] = self.reserved;
        let m = self.margin(spot, slim);
        let x = if spot.is_left() {
            l + MARGIN
        } else if spot.is_right() {
            self.size.0 - r - MARGIN - w
        } else {
            l + (self.size.0 - l - r - w) / 2
        };
        let y = if spot.is_top() {
            t + m
        } else {
            self.size.1 - b - m - h
        };
        (x, y, w, h)
    }

    fn is_blocked(&self, spot: Spot, size: (u32, u32), slim: bool) -> bool {
        let (x, y, w, h) = self.badge_rect(spot, size, slim);
        self.blockers
            .iter()
            .any(|&(bx, by, bw, bh)| x < bx + bw && bx < x + w && y < by + bh && by < y + h)
    }
}

/// Horizontal and default vertical margin (no layout known).
pub const fn default_margin() -> i32 {
    MARGIN
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OutputMemory {
    layout: String,
    /// Spots where something else showed up.
    taken: Vec<Spot>,
}

/// `badge.json`: the user's choice, and what was learned per screen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<Spot>,
    #[serde(default)]
    outputs: BTreeMap<String, OutputMemory>,
}

impl Memory {
    pub fn path() -> PathBuf {
        crate::profiles::default_profiles_path().with_file_name("badge.json")
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let tmp = path.with_extension(format!("json.{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)
            .and_then(|()| std::fs::rename(&tmp, path))
            .with_context(|| format!("write {}", path.display()))
    }

    /// The spot for `output`. Returns whether something new was learned (worth saving).
    pub fn choose(&mut self, output: &str, layout: &Layout, size: (u32, u32)) -> (Spot, bool) {
        if let Some(spot) = self.fixed {
            return (spot, false);
        }
        let mem = self.outputs.entry(output.to_string()).or_default();
        let before = mem.clone();
        let signature = layout.signature();
        if mem.layout != signature {
            *mem = OutputMemory {
                layout: signature,
                taken: Vec::new(),
            };
        }
        let free = Spot::ORDER.into_iter().find(|s| {
            if mem.taken.contains(s) {
                return false;
            }
            let blocked = layout.is_blocked(*s, size, layout.fits_gap(*s));
            if blocked {
                mem.taken.push(*s);
            }
            !blocked
        });
        let spot = free.unwrap_or_else(|| {
            // Everything was used at some time: start over rather than wander around.
            mem.taken.clear();
            Spot::ORDER[0]
        });
        (spot, *mem != before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITORS: &str = r#"[{"name":"eDP-1","x":0,"y":0,"width":1920,"height":1080,"scale":1,
        "transform":0,"reserved":[0,0,0,0]},
        {"name":"DP-1","x":1920,"y":0,"width":2560,"height":1440,"scale":2,"transform":1,
        "reserved":[0,40,0,0]}]"#;

    fn layers(extra: &str) -> String {
        format!(
            r#"{{"eDP-1":{{"levels":{{"0":[],"1":[{{"x":8,"y":8,"w":1904,"h":52,"namespace":"waybar"}}],
            "2":[],"3":[{{"x":0,"y":0,"w":1920,"h":1080,"namespace":"shell"}},
            {{"x":700,"y":1,"w":300,"h":18,"namespace":"linux-desktop-mcp-badge"}}{extra}]}}}}}}"#
        )
    }

    fn layout(extra: &str, gaps: &str) -> Layout {
        let gaps = format!(r#"{{"option":"general:gaps_out","css":"{gaps}","set":true}}"#);
        Layout::from_hyprland("eDP-1", MONITORS, &layers(extra), &gaps).unwrap()
    }

    const NOTIFICATION_TOP: &str =
        r#",{"x":760,"y":10,"w":400,"h":90,"namespace":"notifications"}"#;

    #[test]
    fn sits_in_the_window_gap_when_it_fits() {
        let l = layout("", "20 20 20 20");
        assert!(l.blockers.is_empty(), "{:?}", l.blockers);
        assert!(l.fits_gap(Spot::Top));
        let (_, y, _, h) = l.badge_rect(Spot::Top, (300, SLIM_HEIGHT), true);
        assert!(y >= 0 && y + h <= 20);
        let (_, y, _, h) = l.badge_rect(Spot::Bottom, (300, SLIM_HEIGHT), true);
        assert!(y >= 1060 && y + h <= 1080);
        assert!(!layout("", "5").fits_gap(Spot::Top));
        assert_eq!(parse_gaps("30 10"), (30, 30));
        assert_eq!(parse_gaps("4 10 25 10"), (4, 25));
    }

    #[test]
    fn scaled_and_rotated_screens_use_logical_pixels() {
        let l = Layout::from_hyprland("DP-1", MONITORS, "{}", "{}").unwrap();
        assert_eq!(l.size, (720, 1280));
        assert_eq!(l.badge_rect(Spot::Top, (200, 30), false).1, 40 + MARGIN);
        assert!(Layout::from_hyprland("nope", MONITORS, "{}", "{}").is_none());
    }

    #[test]
    fn stays_put_and_moves_once_when_the_spot_is_used() {
        let mut m = Memory::default();
        let size = (300, SLIM_HEIGHT);
        let plain = layout("", "20");
        assert_eq!(m.choose("eDP-1", &plain, size), (Spot::Top, true));
        assert_eq!(m.choose("eDP-1", &plain, size), (Spot::Top, false));
        // A notification shows up there: move, and stay moved after it closes.
        let busy = layout(NOTIFICATION_TOP, "20");
        assert_eq!(m.choose("eDP-1", &busy, size), (Spot::Bottom, true));
        assert_eq!(m.choose("eDP-1", &plain, size), (Spot::Bottom, false));
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<Memory>(&text).unwrap(), m);
        // A new layout starts over; the user's own choice always wins.
        let mut bar = plain;
        bar.reserved = [0, 40, 0, 0];
        assert_eq!(m.choose("eDP-1", &bar, size), (Spot::Top, true));
        m.fixed = Some(Spot::TopRight);
        assert_eq!(m.choose("eDP-1", &busy, size), (Spot::TopRight, false));
    }
}
