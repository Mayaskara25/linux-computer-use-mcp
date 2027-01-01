//! `desktop_window` (move and resize), and keeping element positions right when windows move.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use super::targets::SEARCH_MAX_ELEMENTS;
use super::{
    ClientSession, screen_request, target_window_block_reason, text_content, windows_matching,
};
use crate::types::{Rect, WindowInfo};

/// Smallest side, and least of a window that must stay on the desktop.
const MIN_VISIBLE: u32 = 50;
const SETTLE_POLL: Duration = Duration::from_millis(100);
const SETTLE_POLLS: usize = 15;

/// The one window `args.window_id` selects.
pub(super) fn named_window<'a>(windows: &'a [WindowInfo], args: &Value) -> Result<&'a WindowInfo> {
    let spec = args
        .get("window_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "all")
        .ok_or_else(|| anyhow!("Missing required string `window_id`"))?;
    match windows_matching(windows, spec)[..] {
        [] => bail!("No mapped window matched `{spec}`"),
        [w] => Ok(w),
        ref many => bail!(
            "`{spec}` matches {} windows ({}); pass one ID",
            many.len(),
            many.iter()
                .map(|w| w.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Where the windows are whose positions a read of `target` depends on: the app's (dialogs
/// included), or all of them for an all-windows read.
pub(super) fn app_rects(
    windows: &[WindowInfo],
    target: Option<&WindowInfo>,
) -> Vec<(String, Rect)> {
    windows
        .iter()
        .filter(|w| target.is_none_or(|t| w.id == t.id || (t.pid.is_some() && w.pid == t.pid)))
        .map(|w| (w.id.clone(), w.rect))
        .collect()
}

/// The requested `x, y` and `width, height`, a missing half taken from the window as it is.
type Geometry = (Option<(i32, i32)>, Option<(u32, u32)>);

fn requested(args: &Value, now: Rect, desktop: Rect) -> Result<Geometry> {
    let int = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| anyhow!("`{key}` must be an integer")),
    };
    let (x, y) = (int("x")?, int("y")?);
    let side = |key: &str, max: u32| match int(key)? {
        None => Ok(None),
        Some(n) => u32::try_from(n)
            .ok()
            .filter(|n| (MIN_VISIBLE..=max).contains(n))
            .map(Some)
            .ok_or_else(|| anyhow!("`{key}` must be from {MIN_VISIBLE} to {max}")),
    };
    let width = side("width", desktop.width)?;
    let height = side("height", desktop.height)?;
    let position = (x.is_some() || y.is_some()).then(|| (x.unwrap_or(now.x), y.unwrap_or(now.y)));
    let size = (width.is_some() || height.is_some())
        .then(|| (width.unwrap_or(now.width), height.unwrap_or(now.height)));
    if position.is_none() && size.is_none() {
        bail!("Give at least one of `x`, `y`, `width`, `height`");
    }
    let (px, py) = position.unwrap_or((now.x, now.y));
    let (w, h) = size.unwrap_or((now.width, now.height));
    let left_on_screen = Rect::new(px, py, w, h).intersect(desktop);
    if left_on_screen.is_none_or(|r| r.width < MIN_VISIBLE || r.height < MIN_VISIBLE) {
        bail!(
            "That leaves less than {MIN_VISIBLE} px of the window on the desktop ({}x{} at {},{}): it was not changed",
            desktop.width,
            desktop.height,
            desktop.x,
            desktop.y
        );
    }
    Ok((position, size))
}

fn reply(w: &WindowInfo, got: Rect, asked: Geometry, note: Option<&str>) -> String {
    let mut text = format!(
        "Window `{}` ({}) is now at x={} y={} width={} height={}",
        w.class, w.id, got.x, got.y, got.width, got.height
    );
    let (position, size) = asked;
    if position.is_some_and(|p| p != (got.x, got.y))
        || size.is_some_and(|s| s != (got.width, got.height))
    {
        text.push_str(
            "; NOT what was asked: the compositor or the app gave something else (tiled, maximized, a minimum or maximum size, or the screen's edges)",
        );
        if let Some(note) = note {
            text.push_str("; ");
            text.push_str(note);
        }
    }
    text
}

impl ClientSession {
    pub(super) async fn tool_window(&mut self, args: &Value) -> Result<Vec<Value>> {
        let windows = self.daemon.backend.list_windows().await?;
        let win = named_window(&windows, args)?.clone();
        if win.class.starts_with("linux-desktop-mcp") {
            bail!("That is linux-desktop-mcp's own window: it was not changed");
        }
        if let Some(ho) = self.daemon.screen_requests.active_handover() {
            if ho.session_id != self.session_id {
                bail!("{}", screen_request::HANDOVER_OTHER_SESSION_BLOCK);
            }
            if !ho.matches_window(&win) {
                bail!(
                    "Input blocked: during a handover, only `{}` ({}) may be moved or resized",
                    ho.window_class,
                    ho.window_id
                );
            }
        }
        let allowed = self.daemon.allowed_workspaces();
        if let Some(why) = target_window_block_reason(&allowed, &windows, Some(&win.id)) {
            bail!("{why}");
        }
        let desktop = self.daemon.backend.desktop_bounds().await?;
        let asked = requested(args, win.rect, desktop)?;
        let note = self
            .daemon
            .backend
            .set_window_geometry(&win.id, asked.0, asked.1)
            .await?;
        // Apps apply a new size when they get to it: wait for it, briefly.
        let mut got = win.rect;
        for _ in 0..SETTLE_POLLS {
            tokio::time::sleep(SETTLE_POLL).await;
            let now = self.daemon.backend.list_windows().await?;
            got = now
                .iter()
                .find(|w| w.id == win.id)
                .context("The window closed")?
                .rect;
            if asked.0.is_none_or(|p| p == (got.x, got.y))
                && asked.1.is_none_or(|s| s == (got.width, got.height))
            {
                break;
            }
        }
        // Screenshot coordinates and element positions from before are of the old place.
        self.last_shot = None;
        self.last_frame_hash = None;
        if self.lane.is_none() {
            // If this fails, the next use of an element ID tries again.
            let _ = self.follow_window(None).await;
        }
        Ok(text_content(reply(&win, got, asked, note.as_deref())))
    }

    /// Read the elements again if their windows have moved or changed size since: their
    /// positions are of the old place. IDs stay with their elements.
    pub(super) async fn follow_window(&mut self, prefetched: Option<&[WindowInfo]>) -> Result<()> {
        if self.elements.read_at().is_empty() {
            return Ok(());
        }
        let owned;
        let windows = match prefetched {
            Some(ws) => ws,
            None => {
                owned = self.daemon.backend.list_windows().await?;
                &owned
            }
        };
        let moved = self
            .elements
            .read_at()
            .iter()
            .any(|(id, rect)| windows.iter().any(|w| &w.id == id && w.rect != *rect));
        let Some(key) = self.window_key.clone().filter(|_| moved) else {
            return Ok(());
        };
        let pinned = self.last_window_arg.take();
        let read = self
            .fresh_map_up_to(Some(&key), SEARCH_MAX_ELEMENTS)
            .await
            .context(
                "A window moved since the snapshot and could not be read again: take a new desktop_snapshot. No input was sent",
            );
        self.last_window_arg = pinned;
        self.last_shot = None;
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DESK: Rect = Rect {
        x: 0,
        y: 0,
        width: 1600,
        height: 900,
    };

    fn ask(args: Value) -> Result<Geometry> {
        requested(&args, Rect::new(100, 100, 400, 300), DESK)
    }

    #[test]
    fn fills_in_the_other_half_and_refuses_bad_geometry() {
        assert_eq!(ask(json!({"x": 5})).unwrap(), (Some((5, 100)), None));
        assert_eq!(ask(json!({"height": 50})).unwrap(), (None, Some((400, 50))));
        for bad in [
            json!({}),
            json!({"width": 49}),
            json!({"width": 1601}),
            json!({"height": -1}),
            json!({"x": "1"}),
            json!({"x": 1551}),
            json!({"x": -351}),
            json!({"y": 851}),
        ] {
            assert!(ask(bad.clone()).is_err(), "{bad}");
        }
        assert!(ask(json!({"x": 1550, "y": -250})).is_ok());
    }

    #[test]
    fn says_when_the_window_got_something_else() {
        let w = WindowInfo {
            id: "7".into(),
            class: "app".into(),
            title: String::new(),
            workspace: "1".into(),
            rect: Rect::new(0, 0, 1, 1),
            focused: false,
            pid: None,
        };
        let asked = (Some((1, 2)), None);
        let ok = reply(&w, Rect::new(1, 2, 9, 9), asked, Some("note"));
        assert!(ok.ends_with("x=1 y=2 width=9 height=9"), "{ok}");
        let other = reply(&w, Rect::new(0, 2, 9, 9), asked, Some("maximized"));
        assert!(other.contains("NOT what was asked") && other.ends_with("maximized"));
    }
}
