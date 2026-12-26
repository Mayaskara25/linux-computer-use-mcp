//! Screen-border overlay (`linux-desktop-mcp overlay`).
//!
//! Draws a click-through border on every output via 4 separate thin edge `wlr-layer-shell`
//! surfaces (`Top`, `Bottom`, `Left`, `Right`) with a simultaneous 4-side emerge/retract
//! animation while an agent is observing (blue), controlling (orange), asking for screen access
//! (pulsing amber + interactive Allow/Deny card), running a screen lease (solid orange +
//! countdown badge), working in the background (teal corner badge, no border), or while the
//! panic stop is engaged (red). Without layer-shell, GNOME shows the same through our Shell
//! extension (`shell_indicator`); elsewhere (X11) it falls back to `notify-send` notifications.

pub mod placement;
pub mod protocol;
pub mod render;
mod shell_indicator;

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{FlockOperation, flock, inotify};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, Proxy as _, QueueHandle};

use self::protocol::{
    AnchorSide, CANVAS_PROTOCOL_VERSION, CanvasAnchor, CanvasCommand, CanvasEvent, CanvasItemKind,
    CanvasItemSpec, MAX_CANVAS_LINE_BYTES, OverlaySocketGuard, bind_overlay_listener,
    verify_peer_uid,
};
use self::render::{
    CanvasButton, CanvasLayout, CanvasRenderer, HandoverBadgeLayout, PickerButton, PickerLayout,
    PromptButton, PromptLayout, format_estimate_duration,
};
use crate::activity::{
    self, ActiveLease, Aggregate, HandoverCandidate, LiveStatus, PendingPrompt, PromptKind, State,
};

/// Environment variable that disables auto-starting the border overlay when set to `"1"`.
pub const NO_OVERLAY_ENV: &str = "LINUX_DESKTOP_MCP_NO_OVERLAY";

/// Frame thickness in logical pixels.
const BORDER_PX: u32 = 6;
/// Duration of the simultaneous 4-side emerge animation (`Idle -> Active`).
const EMERGE_DURATION: Duration = Duration::from_millis(110);
/// Duration of the simultaneous 4-side retract animation (`Active -> Idle`).
const RETRACT_DURATION: Duration = Duration::from_millis(100);
/// Frame pacing interval used *only* while an emerge/retract animation is active.
const ANIM_FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Minimum interval between companion-canvas redraws (≤60 fps coalescing for streaming bubbles).
const CANVAS_FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Margin from screen edges for corner-anchored companion canvas items.
const CANVAS_CORNER_MARGIN: i32 = 16;
/// Vertical gap between stacked corner-anchored companion canvas items.
const CANVAS_STACK_GAP: i32 = 10;
/// Frame pacing while pulsing the amber asking border (~30 fps).
const PULSE_FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Redraw interval for the prompt card while a draining deadline bar is visible.
const PROMPT_BAR_INTERVAL: Duration = Duration::from_millis(150);
/// Refresh interval while showing the lease countdown badge.
const LEASE_TICK_INTERVAL: Duration = Duration::from_millis(200);
/// Coarse heartbeat while steady/idle with `inotify` active (for dead-PID pruning & auto-exit).
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Polling interval used only if `inotify` fails to initialize.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How often the overlay prunes dead/corrupt state files.
const PRUNE_INTERVAL: Duration = Duration::from_secs(30);
/// Debounce window before emitting an "Agent released the screen" fallback notification.
const NOTIFY_IDLE_DEBOUNCE: Duration = Duration::from_secs(10);
/// Exit after this long without any live server state file.
const NO_SERVER_EXIT: Duration = Duration::from_secs(60);

/// Returns `true` if `LINUX_DESKTOP_MCP_NO_OVERLAY=1` is set.
pub fn is_disabled() -> bool {
    std::env::var(NO_OVERLAY_ENV).is_ok_and(|v| v == "1")
}

/// An unfinished task stays on screen this long after its last call: agents think for minutes.
const THINKING_MAX_MS: u64 = 5 * 60 * 1000;
/// The same for an agent that has only looked: often it was a single question, and it forgot to say
/// that it is done.
const LOOKED_MAX_MS: u64 = 30 * 1000;
/// From here on the badge says how long the agent has been quiet.
const QUIET_AFTER_MS: u64 = 45 * 1000;
/// An older note gives way to the last action: it probably describes a step long done.
const NOTE_FRESH_MS: u64 = 4 * 60 * 1000;
/// How long "Finished" stays on screen.
const DONE_SHOW_MS: u64 = 20 * 1000;
/// Refresh interval while a task status shows (it ages, then goes away).
const STATUS_TICK_INTERVAL: Duration = Duration::from_secs(1);

/// What the task status says while no tool call is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusPhase {
    /// Between calls, `quiet_ms` after the last one.
    Thinking { quiet_ms: u64 },
    /// The agent said it is finished.
    Done,
}

/// The task status phase to show at `now_ms`, if it is still worth showing.
pub fn status_phase(status: &LiveStatus, now_ms: u64) -> Option<StatusPhase> {
    if status.status.done {
        let age = now_ms.saturating_sub(status.status.updated_ms);
        return (age < DONE_SHOW_MS).then_some(StatusPhase::Done);
    }
    let quiet_ms = now_ms.saturating_sub(status.last_activity_ms);
    let max_ms = if status.status.looked_only {
        LOOKED_MAX_MS
    } else {
        THINKING_MAX_MS
    };
    (quiet_ms < max_ms).then_some(StatusPhase::Thinking { quiet_ms })
}

/// The agent's own words, else its last action.
fn status_line(agg: &Aggregate, now_ms: u64) -> Option<&str> {
    let s = &agg.status.as_ref()?.status;
    if s.done {
        return None;
    }
    let fresh = now_ms.saturating_sub(s.updated_ms) < NOTE_FRESH_MS || s.action.is_empty();
    [fresh.then_some(&s.note), Some(&s.action)]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .find(|t| !t.is_empty())
}

/// Carry a "finished" status over the exit of the process that reported it (stdio servers end with
/// their client). [`status_phase`] expires it; any newer status replaces it.
fn keep_finished(last: &mut Option<LiveStatus>, agg: &mut Aggregate) {
    match &agg.status {
        Some(s) => *last = Some(s.clone()).filter(|s| s.status.done),
        None => agg.status = last.clone(),
    }
}

fn with_line(head: &str, line: Option<&str>) -> String {
    match line {
        Some(l) => format!("{head} · {l}"),
        None => head.to_string(),
    }
}

/// Badge while nothing is running: thinking, or finished.
fn idle_badge(agg: &Aggregate, now_ms: u64) -> Option<BadgeSpec> {
    let live = agg.status.as_ref()?;
    let (rgb, text) = match status_phase(live, now_ms)? {
        StatusPhase::Done => {
            let what = Some(live.status.note.as_str()).filter(|n| !n.is_empty());
            (DONE_BADGE_RGB, with_line("Agent finished", what))
        }
        StatusPhase::Thinking { quiet_ms } => {
            let head = if agg.own_screen {
                "Agent thinking (on its own screen)"
            } else if live.status.background {
                "Agent thinking (in background)"
            } else {
                "Agent thinking"
            };
            let head = if quiet_ms >= QUIET_AFTER_MS {
                // Steps of 15 s: a badge that changes every second is a distraction.
                let secs = quiet_ms / 15_000 * 15;
                format!("{head}, quiet for {}", format_estimate_duration(secs))
            } else {
                head.to_string()
            };
            let rgb = if live.status.background {
                BADGE_RGB
            } else {
                THINKING_BADGE_RGB
            };
            (rgb, with_line(&head, status_line(agg, now_ms)))
        }
    };
    Some(BadgeSpec {
        rgb,
        text,
        handover_daemon_pid: None,
    })
}

/// Which of the 4 screen-edge `LayerSurface` strips a surface represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

impl Edge {
    pub const ALL: [Edge; 4] = [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right];
}

/// Corner badge content and fill colour for the current aggregate state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadgeSpec {
    pub rgb: [u8; 3],
    pub text: String,
    /// When `Some(daemon_pid)`, this is an active handover badge with a clickable Take back button
    /// routing `"takeback"` to `approve-<daemon_pid>.sock`.
    pub handover_daemon_pid: Option<u32>,
}

/// Format the handover badge's status text (no draining bar; text only): the agent's own `note`
/// when it gave one, then its estimate.
pub fn format_handover_badge_text(
    lease: &ActiveLease,
    note: Option<&str>,
    now_wall_ms: u64,
) -> String {
    let base = handover_estimate_text(lease, now_wall_ms);
    with_line(&base, note.filter(|n| !n.is_empty()))
}

fn handover_estimate_text(lease: &ActiveLease, now_wall_ms: u64) -> String {
    if lease.awaiting_estimate {
        return "AGENT HAS THE SCREEN · waiting for estimate".to_string();
    }
    if now_wall_ms >= lease.ends_at_ms {
        return "AGENT HAS THE SCREEN · agent's estimate passed".to_string();
    }
    let rem_s = lease.ends_at_ms.saturating_sub(now_wall_ms).div_ceil(1000);
    let rem = format_estimate_duration(rem_s);
    let upd = match lease.estimate_updated_ms {
        Some(ts) => {
            let ago = now_wall_ms.saturating_sub(ts) / 1000;
            if ago < 5 {
                ", just updated".to_string()
            } else if ago < 60 {
                format!(", updated {ago} s ago")
            } else {
                format!(", updated {} min ago", ago / 60)
            }
        }
        None => String::new(),
    };
    format!("AGENT HAS THE SCREEN · agent estimates {rem} left{upd}")
}

/// Compute the corner badge for `agg` at wall-clock time `now_wall_ms`, if any should show.
pub fn badge_spec_for(agg: &Aggregate, now_wall_ms: u64) -> Option<BadgeSpec> {
    if agg.stopped {
        return None;
    }
    match agg.state {
        State::Background => Some(BadgeSpec {
            rgb: BADGE_RGB,
            text: with_line(BADGE_TEXT, status_line(agg, now_wall_ms)),
            handover_daemon_pid: None,
        }),
        State::Asking => Some(BadgeSpec {
            rgb: ASKING_BADGE_RGB,
            text: ASKING_BADGE_TEXT.to_string(),
            handover_daemon_pid: None,
        }),
        State::Lease => {
            if let Some(l) = agg.active_lease.as_ref().filter(|l| l.handover) {
                Some(BadgeSpec {
                    rgb: LEASE_BADGE_RGB,
                    text: format_handover_badge_text(
                        l,
                        agg.status
                            .as_ref()
                            .filter(|s| s.pid == l.daemon_pid && !s.status.done)
                            .map(|s| s.status.note.as_str()),
                        now_wall_ms,
                    ),
                    handover_daemon_pid: Some(l.daemon_pid),
                })
            } else {
                let secs = agg
                    .active_lease
                    .as_ref()
                    .map(|l| l.ends_at_ms.saturating_sub(now_wall_ms).div_ceil(1000))
                    .unwrap_or(0);
                Some(BadgeSpec {
                    rgb: LEASE_BADGE_RGB,
                    text: format!("Agent using your screen: {secs} s"),
                    handover_daemon_pid: None,
                })
            }
        }
        State::Controlling => agg.status.as_ref().map(|_| BadgeSpec {
            rgb: LEASE_BADGE_RGB,
            text: with_line(
                "Agent using mouse and keyboard",
                status_line(agg, now_wall_ms),
            ),
            handover_daemon_pid: None,
        }),
        State::Observing => agg
            .status
            .as_ref()
            .filter(|s| !s.status.done)
            .map(|_| BadgeSpec {
                rgb: THINKING_BADGE_RGB,
                text: with_line("Agent working", status_line(agg, now_wall_ms)),
                handover_daemon_pid: None,
            }),
        State::Idle => idle_badge(agg, now_wall_ms),
    }
}

/// Whether the background-work badge shows: only background work (a border state wins).
pub fn badge_for(agg: &Aggregate) -> bool {
    !agg.stopped && agg.state == State::Background
}

/// Opaque RGB colour for the aggregate state (`None` = idle / hide border).
pub fn color_for(agg: &Aggregate, now_wall_ms: u64) -> Option<[u8; 3]> {
    if agg.stopped {
        return Some([0xEF, 0x44, 0x44]);
    }
    match agg.state {
        // Background work leaves the user's screen alone: a corner badge, no border.
        State::Background => None,
        // Between calls of a task on the user's screen the border stays: the agent is not done.
        State::Idle => agg
            .status
            .as_ref()
            .and_then(|s| match status_phase(s, now_wall_ms)? {
                StatusPhase::Thinking { .. } if !s.status.background => Some(OBSERVING_RGB),
                StatusPhase::Thinking { .. } | StatusPhase::Done => None,
            }),
        State::Observing => Some(OBSERVING_RGB),
        State::Controlling | State::Lease => Some([0xF9, 0x73, 0x16]),
        State::Asking => Some([0xF5, 0x9E, 0x0B]),
    }
}

/// Smooth pulsing amber RGB colour while waiting for the user to approve/deny a screen request.
pub fn pulse_amber(elapsed_secs: f32) -> [u8; 3] {
    // Smooth sine pulse (~1.4 s period) between bright amber #F59E0B and warm amber #B45309.
    let phase = (elapsed_secs * std::f32::consts::TAU / 1.4).sin() * 0.5 + 0.5;
    let lerp = |a: u8, b: u8| -> u8 {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * phase)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [lerp(0xB4, 0xFB), lerp(0x53, 0xBF), lerp(0x09, 0x24)]
}

/// The screen request to ask the user about. During an approved step lease and after a Stop none
/// is; during a handover the agent can still ask for more.
fn prompt_to_show(agg: &Aggregate) -> Option<&PendingPrompt> {
    let step_lease = agg.active_lease.as_ref().is_some_and(|l| !l.handover);
    (!agg.stopped && !step_lease)
        .then_some(agg.pending_prompt.as_ref())
        .flatten()
}

/// Remaining fraction (`0.0..=1.0`) and whole seconds left for a prompt with `deadline_ms`.
pub fn deadline_progress(prompt: &PendingPrompt, now_wall_ms: u64) -> Option<(f32, u64)> {
    let dl = prompt.deadline_ms?;
    let total = dl.saturating_sub(prompt.created_ms).max(1);
    let rem_ms = dl.saturating_sub(now_wall_ms);
    let frac = (rem_ms as f32 / total as f32).clamp(0.0, 1.0);
    let secs = rem_ms.div_ceil(1000);
    Some((frac, secs))
}

/// Text of the background-work badge (the font below covers these characters).
pub const BADGE_TEXT: &str = "AGENT WORKING IN BACKGROUND";
/// Text of the pending screen-request badge.
pub const ASKING_BADGE_TEXT: &str = "AGENT WAITING FOR YOUR SCREEN";
/// Border while the agent looks at the screen or thinks: blue.
const OBSERVING_RGB: [u8; 3] = [0x3B, 0x82, 0xF6];
/// Badge fill while the agent looks or thinks: a darker blue, for white text.
const THINKING_BADGE_RGB: [u8; 3] = [0x1D, 0x4E, 0xD8];
/// Badge fill once the agent finished: green.
const DONE_BADGE_RGB: [u8; 3] = [0x15, 0x80, 0x3D];
/// Badge fill: teal, distinct from the observing blue and controlling orange borders.
const BADGE_RGB: [u8; 3] = [0x0F, 0x76, 0x6E];
/// Badge fill while waiting for user approval: amber.
const ASKING_BADGE_RGB: [u8; 3] = [0xD9, 0x77, 0x06];
/// Badge fill during an active screen lease: orange.
const LEASE_BADGE_RGB: [u8; 3] = [0xEA, 0x58, 0x0C];
/// Glyph scale, padding and corner radius of the legacy bitmap badge, in logical pixels.
const BADGE_GLYPH_SCALE: u32 = 2;
const BADGE_PAD_X: u32 = 12;
const BADGE_PAD_Y: u32 = 7;
const BADGE_DOT: u32 = 8;
const BADGE_MARGIN: i32 = 12;
/// How often a visible badge checks whether something else appeared in its spot.
const PLACE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const PROMPT_TOP_MARGIN: i32 = 52;

/// 5x7 glyphs (one byte per row, low 5 bits, MSB = leftmost) for the badge text.
fn glyph(c: char) -> [u8; 7] {
    match c {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        _ => [0; 7],
    }
}

/// Logical size of the bitmap badge for `text`.
pub fn badge_size(text: &str) -> (u32, u32) {
    let n = text.chars().count() as u32;
    let text_w = n * 6 * BADGE_GLYPH_SCALE - BADGE_GLYPH_SCALE;
    (
        BADGE_PAD_X * 2 + BADGE_DOT + BADGE_PAD_X / 2 + text_w,
        BADGE_PAD_Y * 2 + 7 * BADGE_GLYPH_SCALE,
    )
}

/// Paint the badge (rounded teal pill, white dot, white text) into an ARGB8888 buffer of
/// `width x height` device pixels at buffer `scale`. Outside the rounded corners is transparent.
pub fn paint_badge(buf: &mut [u8], width: u32, height: u32, scale: u32, text: &str) {
    let (w, h) = (width as usize, height as usize);
    let total = w.saturating_mul(h).saturating_mul(4);
    if total == 0 || buf.len() < total {
        return;
    }
    let buf = &mut buf[..total];
    buf.fill(0);
    let s = scale.max(1);
    let fill = [BADGE_RGB[2], BADGE_RGB[1], BADGE_RGB[0], 0xFF];
    let white = [0xFF, 0xFF, 0xFF, 0xFF];
    let r = height as f32 / 2.0;
    let inside_pill = |x: i64, y: i64| {
        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
        let cx = px.clamp(r, width as f32 - r);
        let (dx, dy) = (px - cx, py - r);
        dx * dx + dy * dy <= r * r
    };
    for y in 0..h {
        for x in 0..w {
            if inside_pill(x as i64, y as i64) {
                buf[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&fill);
            }
        }
    }
    let mut put = |x: u32, y: u32| {
        if (x as usize) < w && (y as usize) < h {
            let i = (y as usize * w + x as usize) * 4;
            buf[i..i + 4].copy_from_slice(&white);
        }
    };
    let d = BADGE_DOT * s;
    let (dx0, dy0) = (BADGE_PAD_X * s, (height - d) / 2);
    let r = (d / 2) as i64;
    for y in 0..d {
        for x in 0..d {
            let (fx, fy) = (x as i64 - r, y as i64 - r);
            if fx * fx + fy * fy <= r * r {
                put(dx0 + x, dy0 + y);
            }
        }
    }
    let gs = BADGE_GLYPH_SCALE * s;
    let mut x0 = dx0 + d + BADGE_PAD_X / 2 * s;
    let y0 = BADGE_PAD_Y * s;
    for c in text.chars() {
        let rows = glyph(c);
        for (ry, bits) in rows.iter().enumerate() {
            for cx in 0..5u32 {
                if bits & (0x10 >> cx) != 0 {
                    for py in 0..gs {
                        for px in 0..gs {
                            put(x0 + cx * gs + px, y0 + ry as u32 * gs + py);
                        }
                    }
                }
            }
        }
        x0 += 6 * gs;
    }
}

/// Cubic ease-out curve `1 - (1 - t)^3` on `t in [0, 1]`.
pub fn ease_out_cubic(t: f32) -> f32 {
    let clamped = t.clamp(0.0, 1.0);
    let inv = 1.0 - clamped;
    1.0 - inv * inv * inv
}

/// Convert normalized animation progress (`0.0..=1.0`) to visible strip thickness in pixels.
/// While emerging, clamps to at least `1` pixel so frame 0 is immediately visible.
pub fn visible_pixels(progress: f32, max_px: u32, emerging: bool) -> u32 {
    if max_px == 0 {
        return 0;
    }
    let p = progress.clamp(0.0, 1.0);
    if emerging {
        ((p * max_px as f32).round() as u32).clamp(1, max_px)
    } else if p <= 0.0 {
        0
    } else {
        ((p * max_px as f32).round() as u32).min(max_px)
    }
}

/// Fill an ARGB8888 (little-endian: B, G, R, A) thin edge buffer with `visible` pixels
/// emerging inward from the screen edge.
///
/// `Top` and `Bottom` span the full screen width and also paint their `visible`-pixel left/right
/// corner columns so all 4 edges meet seamlessly with zero corner gaps at every animation frame.
pub fn paint_edge(buf: &mut [u8], edge: Edge, width: u32, height: u32, visible: u32, rgb: [u8; 3]) {
    let w = width as usize;
    let h = height as usize;
    let total_bytes = w.saturating_mul(h).saturating_mul(4);
    if total_bytes == 0 || buf.len() < total_bytes {
        return;
    }
    let slice = &mut buf[..total_bytes];
    if visible == 0 {
        slice.fill(0);
        return;
    }

    let px = [rgb[2], rgb[1], rgb[0], 0xFF];
    let stride = w * 4;
    let fill_solid = |dst: &mut [u8]| {
        for chunk in dst.as_chunks_mut::<4>().0 {
            *chunk = px;
        }
    };

    match edge {
        Edge::Top => {
            let vis_y = (visible as usize).min(h);
            let vis_x = (visible as usize).min(w);
            if vis_y == h {
                fill_solid(slice);
                return;
            }
            fill_solid(&mut slice[..vis_y * stride]);
            for y in vis_y..h {
                let row = &mut slice[y * stride..(y + 1) * stride];
                row.fill(0);
                fill_solid(&mut row[..vis_x * 4]);
                fill_solid(&mut row[(w - vis_x) * 4..]);
            }
        }
        Edge::Bottom => {
            let vis_y = (visible as usize).min(h);
            let vis_x = (visible as usize).min(w);
            if vis_y == h {
                fill_solid(slice);
                return;
            }
            let solid_start = h - vis_y;
            for y in 0..solid_start {
                let row = &mut slice[y * stride..(y + 1) * stride];
                row.fill(0);
                fill_solid(&mut row[..vis_x * 4]);
                fill_solid(&mut row[(w - vis_x) * 4..]);
            }
            fill_solid(&mut slice[solid_start * stride..]);
        }
        Edge::Left => {
            let vis_x = (visible as usize).min(w);
            if vis_x == w {
                fill_solid(slice);
                return;
            }
            for y in 0..h {
                let row = &mut slice[y * stride..(y + 1) * stride];
                fill_solid(&mut row[..vis_x * 4]);
                row[vis_x * 4..].fill(0);
            }
        }
        Edge::Right => {
            let vis_x = (visible as usize).min(w);
            if vis_x == w {
                fill_solid(slice);
                return;
            }
            let split = (w - vis_x) * 4;
            for y in 0..h {
                let row = &mut slice[y * stride..(y + 1) * stride];
                row[..split].fill(0);
                fill_solid(&mut row[split..]);
            }
        }
    }
}

/// Fill an ARGB8888 (little-endian: B, G, R, A) full-rectangle buffer with a `thickness`-pixel
/// frame and a fully transparent interior.
pub fn paint_frame(buf: &mut [u8], width: u32, height: u32, thickness: u32, rgb: [u8; 3]) {
    let px = [rgb[2], rgb[1], rgb[0], 0xFF];
    for y in 0..height {
        let edge_row = y < thickness || y >= height.saturating_sub(thickness);
        for x in 0..width {
            let on = edge_row || x < thickness || x >= width.saturating_sub(thickness);
            let i = ((y * width + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(if on { &px } else { &[0, 0, 0, 0] });
        }
    }
}

/// Try to become the single overlay instance. `Ok(None)` means another instance holds the lock.
/// Retries 3 times with 5 ms backoff so a concurrent `overlay_running()` probe cannot cause a
/// freshly spawned overlay to exit prematurely.
pub fn acquire_lock(dir: &Path) -> Result<Option<File>> {
    activity::ensure_dir(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("overlay.lock"))
        .context("Failed to open overlay.lock")?;
    for attempt in 0..3 {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(Some(file)),
            Err(rustix::io::Errno::WOULDBLOCK) => {
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Err(e) => return Err(e).context("flock overlay.lock"),
        }
    }
    Ok(None)
}

/// Whether an overlay process currently holds the lock (used by `doctor` and `ActivityTracker`).
pub fn overlay_running(dir: &Path) -> bool {
    let path = dir.join("overlay.lock");
    let Ok(file) = OpenOptions::new().read(true).open(&path) else {
        return false;
    };
    match flock(&file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => {
            let _ = flock(&file, FlockOperation::Unlock);
            false
        }
        Err(rustix::io::Errno::WOULDBLOCK) => true,
        Err(_) => false,
    }
}

/// Does the running Wayland compositor advertise `zwlr_layer_shell_v1`?
pub fn layer_shell_available() -> Result<bool> {
    let conn = Connection::connect_to_env().context("cannot connect to Wayland display")?;
    let (globals, _queue) = registry_queue_init::<Probe>(&conn)?;
    Ok(globals
        .contents()
        .with_list(|list| list.iter().any(|g| g.interface == "zwlr_layer_shell_v1")))
}

struct Probe;
impl
    wayland_client::Dispatch<
        wayland_client::protocol::wl_registry::WlRegistry,
        wayland_client::globals::GlobalListContents,
    > for Probe
{
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_registry::WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Event-driven `inotify` watcher for the activity state directory.
struct DirWatcher {
    fd: Option<OwnedFd>,
}

impl DirWatcher {
    fn new(dir: &Path) -> Self {
        let flags = inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC;
        let watch_flags = inotify::WatchFlags::CREATE
            | inotify::WatchFlags::DELETE
            | inotify::WatchFlags::MOVED_TO
            | inotify::WatchFlags::CLOSE_WRITE;
        let fd = inotify::init(flags)
            .and_then(|fd| {
                inotify::add_watch(&fd, dir, watch_flags)?;
                Ok(fd)
            })
            .map_err(|err| {
                eprintln!(
                    "linux-desktop-mcp overlay: inotify unavailable ({err}); falling back to polling"
                );
            })
            .ok();
        Self { fd }
    }

    fn is_active(&self) -> bool {
        self.fd.is_some()
    }

    fn drain(&self) {
        let Some(fd) = &self.fd else {
            return;
        };
        let mut buf = [0u8; 4096];
        loop {
            match rustix::io::read(fd, &mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => break,
                Err(_) => break,
            }
        }
    }
}

fn duration_to_timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: d.as_secs() as _,
        tv_nsec: d.subsec_nanos() as _,
    }
}

/// Polls the state directory and decides when to exit.
struct Watch {
    dir: PathBuf,
    last_live: Instant,
}

impl Watch {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            last_live: Instant::now(),
        }
    }

    /// `None` once no server has existed for `NO_SERVER_EXIT`.
    fn poll(&mut self) -> Option<Aggregate> {
        let agg = activity::aggregate(&self.dir);
        if agg.live > 0 {
            self.last_live = Instant::now();
        } else if self.last_live.elapsed() >= NO_SERVER_EXIT {
            return None;
        }
        Some(agg)
    }
}

/// Entry point for the `overlay` subcommand. Blocks until auto-exit.
pub fn run() -> Result<()> {
    let dir = activity::state_dir();
    let Some(_lock) = acquire_lock(&dir)? else {
        return Ok(());
    };
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_wayland {
        eprintln!("linux-desktop-mcp overlay: no WAYLAND_DISPLAY; using notifications only");
        return notify_loop(dir);
    }
    match run_layer_shell(&dir) {
        Ok(()) => Ok(()),
        Err(Fallback::Unsupported(why)) => {
            eprintln!(
                "linux-desktop-mcp overlay: {why}; using notifications only (no screen border)"
            );
            notify_loop(dir)
        }
        Err(Fallback::Fatal(err)) => Err(err),
    }
}

enum Fallback {
    Unsupported(String),
    Fatal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Fallback {
    fn from(e: E) -> Self {
        Fallback::Fatal(e.into())
    }
}

/// Pure notification state machine with 10 s idle-release debounce.
#[derive(Debug, Clone)]
struct NotifyTracker {
    last_notified: (bool, State),
    idle_since: Option<Instant>,
}

impl NotifyTracker {
    fn new() -> Self {
        Self {
            last_notified: (false, State::Idle),
            idle_since: None,
        }
    }

    fn message_for(stopped: bool, state: State) -> &'static str {
        if stopped {
            return "Agent input STOPPED (run `linux-desktop-mcp resume`)";
        }
        match state {
            State::Idle => "Agent released the screen",
            State::Background => "Agent is working in the background: keep using your screen",
            State::Observing => "Agent is observing the screen",
            State::Controlling => "Agent is controlling the screen",
            State::Asking => "Agent is waiting for your screen",
            State::Lease => "Agent is using your screen (approved lease)",
        }
    }

    /// Evaluate the current aggregate state at `now` and return a notification message if one
    /// should be emitted now.
    fn update(&mut self, agg: &Aggregate, now: Instant) -> Option<&'static str> {
        let current = (agg.stopped, agg.state);
        let phase = agg
            .status
            .as_ref()
            .and_then(|s| status_phase(s, activity::now_ms()));
        if current == (false, State::Idle) {
            match phase {
                // Between two calls of a task: nothing was released.
                Some(StatusPhase::Thinking { .. }) => {
                    self.idle_since = None;
                    return None;
                }
                // `DoneNotifier` says so, with the agent's words.
                Some(StatusPhase::Done) => {
                    self.last_notified = (false, State::Idle);
                    self.idle_since = None;
                    return None;
                }
                None => {}
            }
            if self.last_notified == (false, State::Idle) {
                self.idle_since = None;
                return None;
            }
            let since = *self.idle_since.get_or_insert(now);
            if now.duration_since(since) >= NOTIFY_IDLE_DEBOUNCE {
                self.last_notified = (false, State::Idle);
                self.idle_since = None;
                return Some(Self::message_for(false, State::Idle));
            }
            return None;
        }

        self.idle_since = None;
        if current != self.last_notified {
            self.last_notified = current;
            return Some(Self::message_for(current.0, current.1));
        }
        None
    }

    fn pending_debounce_remaining(&self, now: Instant) -> Option<Duration> {
        let since = self.idle_since?;
        Some(NOTIFY_IDLE_DEBOUNCE.saturating_sub(now.duration_since(since)))
    }
}

/// Sends one desktop notification when an agent says it is finished, so a user who was not looking
/// at the badge still learns of it (and finds it in the notification history).
#[derive(Debug, Clone, Default)]
struct DoneNotifier {
    /// `(pid, updated_ms)` of the last finish already reported.
    seen: Option<(u32, u64)>,
}

impl DoneNotifier {
    fn update(&mut self, agg: &Aggregate, now_ms: u64) -> Option<String> {
        let live = agg.status.as_ref()?;
        if status_phase(live, now_ms) != Some(StatusPhase::Done) {
            return None;
        }
        let key = (live.pid, live.status.updated_ms);
        if self.seen == Some(key) {
            return None;
        }
        self.seen = Some(key);
        // Some notification servers render markup in the text: plain characters only.
        let note = live.status.note.replace('&', "+").replace(['<', '>'], " ");
        Some(with_line(
            "Agent finished",
            Some(note.as_str()).filter(|n| !n.is_empty()),
        ))
    }
}

/// Non-blocking `notify-send` launcher: replaces prior notifications in place, stops retrying
/// after `ENOENT`, and reaps child processes via `try_wait()` without spawning any OS threads.
struct Notifier {
    missing: bool,
    children: Vec<Child>,
}

impl Notifier {
    fn new() -> Self {
        Self {
            missing: false,
            children: Vec::new(),
        }
    }

    fn reap(&mut self) {
        self.children
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
    }

    fn send(&mut self, msg: &str) {
        self.reap();
        if self.missing {
            return;
        }
        if self.children.len() >= 4 {
            return;
        }
        match Command::new("notify-send")
            .args([
                "-a",
                "linux-desktop-mcp",
                "-h",
                "string:x-canonical-private-synchronous:linux-desktop-mcp",
                msg,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => self.children.push(child),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.missing = true;
                eprintln!(
                    "linux-desktop-mcp overlay: notify-send not found; disabling fallback notifications"
                );
            }
            Err(err) => eprintln!("linux-desktop-mcp overlay: notify-send failed: {err}"),
        }
    }
}

impl Drop for Notifier {
    fn drop(&mut self) {
        self.reap();
    }
}

const PICKER_TIMEOUT_MS: u64 = activity::PICKER_OFFER_TTL_MS;

enum PromptNotifyEvent {
    NotifId(String),
    Decision(String),
    Closed,
}

/// How long a request stays quiet after the user closed its notification without an answer.
const REPROMPT_AFTER: Duration = Duration::from_secs(60);

struct ActivePromptNotify {
    prompt: PendingPrompt,
    child: Child,
    rx: mpsc::Receiver<PromptNotifyEvent>,
    notif_id: Option<String>,
    last_refresh: Instant,
    update_children: Vec<Child>,
}

/// Secondary notification-action prompt (`notify-send --wait -A allow=Allow -A deny=Deny`) for
/// setups without `wlr-layer-shell`. Silently skips when actions are unsupported or `notify-send`
/// is missing. Always critical: GNOME shows the buttons of other notifications only after the user
/// expands them, and hides those after 4 s. Refreshes `-h int:value:<percent>` once per second for time-bound requests.
struct PromptNotifier {
    dir: PathBuf,
    missing: bool,
    active: Option<ActivePromptNotify>,
    /// Request whose notification the user closed without an answer, and when.
    dismissed: Option<(String, Instant)>,
}

impl PromptNotifier {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            missing: false,
            active: None,
            dismissed: None,
        }
    }

    fn format_body(prompt: &PendingPrompt) -> String {
        let mut body = format!("{}\n{}", prompt.window_label, prompt.reason);
        for (i, s) in prompt.steps.iter().take(5).enumerate() {
            body.push_str(&format!("\n{}. {s}", i + 1));
        }
        if prompt.steps.len() > 5 {
            body.push_str(&format!("\n+{} more step(s)", prompt.steps.len() - 5));
        }
        body
    }

    fn clear_active(&mut self) {
        if let Some(mut act) = self.active.take() {
            close_notify_send(&mut act.child);
            for mut c in act.update_children {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn update(&mut self, prompt: Option<&PendingPrompt>, now: Instant) {
        if self.missing {
            return;
        }
        let Some(prompt) = prompt else {
            self.clear_active();
            return;
        };

        let same = self
            .active
            .as_ref()
            .is_some_and(|a| a.prompt.request_id == prompt.request_id);
        if !same {
            self.clear_active();
            // Closing it is no answer, so ask again, but not at once.
            if self.dismissed.as_ref().is_some_and(|(id, at)| {
                *id == prompt.request_id && now.duration_since(*at) < REPROMPT_AFTER
            }) {
                return;
            }
            let summary = if prompt.kind == PromptKind::Handover {
                "Screen handover requested"
            } else if prompt.deadline_ms.is_some() {
                "Screen access requested (time-bound)"
            } else {
                "Screen access requested"
            };
            let body = Self::format_body(prompt);
            let mut cmd = Command::new("notify-send");
            cmd.args(["-a", "linux-desktop-mcp", "--wait", "-u", "critical"]);
            if prompt.deadline_ms.is_some() {
                cmd.args(["--print-id", "-h", "int:value:100"]);
            }
            if prompt.kind == PromptKind::Handover {
                cmd.args(["-A", "handover=Hand over", "-A", "deny=Deny"]);
            } else if prompt.offer_handover {
                cmd.args([
                    "-A",
                    "allow=Allow",
                    "-A",
                    "handover=Let it finish",
                    "-A",
                    "deny=Deny",
                ]);
            } else {
                cmd.args(["-A", "allow=Allow", "-A", "deny=Deny"]);
            }
            cmd.args([summary, &body])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            match cmd.spawn() {
                Ok(mut child) => {
                    let (tx, rx) = mpsc::channel();
                    let has_deadline = prompt.deadline_ms.is_some();
                    if let Some(stdout) = child.stdout.take() {
                        std::thread::spawn(move || {
                            let reader = BufReader::new(stdout);
                            let mut saw_id = !has_deadline;
                            for line in reader.lines().map_while(Result::ok) {
                                let t = line.trim();
                                if t.is_empty() {
                                    continue;
                                }
                                if !saw_id && t.chars().all(|c| c.is_ascii_digit()) {
                                    saw_id = true;
                                    let _ = tx.send(PromptNotifyEvent::NotifId(t.to_string()));
                                    continue;
                                }
                                match t {
                                    "allow" | "handover" | "deny" => {
                                        let _ = tx.send(PromptNotifyEvent::Decision(t.to_string()));
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            let _ = tx.send(PromptNotifyEvent::Closed);
                        });
                    }
                    self.active = Some(ActivePromptNotify {
                        prompt: prompt.clone(),
                        child,
                        rx,
                        notif_id: None,
                        last_refresh: now,
                        update_children: Vec::new(),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.missing = true;
                }
                Err(_) => {}
            }
            return;
        }

        // Poll stdout events and refresh deadline progress bar once a second.
        let mut decision = None;
        let mut finished = false;
        if let Some(act) = self.active.as_mut() {
            act.update_children
                .retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_)) | Err(_)));
            while let Ok(ev) = act.rx.try_recv() {
                match ev {
                    PromptNotifyEvent::NotifId(id) => act.notif_id = Some(id),
                    PromptNotifyEvent::Decision(allow) => {
                        decision =
                            Some((act.prompt.daemon_pid, act.prompt.request_id.clone(), allow));
                    }
                    // Comes after any decision, unlike the exit of the process.
                    PromptNotifyEvent::Closed => finished = true,
                }
            }
            if !finished
                && decision.is_none()
                && let (Some(notif_id), Some((frac, secs))) = (
                    act.notif_id.as_deref(),
                    deadline_progress(&act.prompt, activity::now_ms()),
                )
                && now.duration_since(act.last_refresh) >= Duration::from_secs(1)
            {
                // An update with buttons waits for an answer too: the next one takes its place.
                for mut c in act.update_children.drain(..) {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                act.last_refresh = now;
                let pct = (frac * 100.0).round().clamp(0.0, 100.0) as u32;
                let summary = format!("Screen access requested ({secs} s left)");
                let body = Self::format_body(&act.prompt);
                if let Ok(c) = Command::new("notify-send")
                    .args([
                        "-a",
                        "linux-desktop-mcp",
                        "-r",
                        notif_id,
                        "-u",
                        "critical",
                        "-h",
                        &format!("int:value:{pct}"),
                        "-A",
                        "allow=Allow",
                        "-A",
                        "deny=Deny",
                        &summary,
                        &body,
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    act.update_children.push(c);
                }
            }
        }
        if let Some((pid, req_id, dec)) = decision {
            let _ = crate::mcp::screen_request::send_prompt_action(&self.dir, pid, &req_id, &dec);
            self.clear_active();
        } else if finished && let Some(act) = &self.active {
            self.dismissed = Some((act.prompt.request_id.clone(), now));
            self.clear_active();
        }
    }

    fn has_active_prompt(&self) -> bool {
        self.active.is_some()
    }
}

impl Drop for PromptNotifier {
    fn drop(&mut self) {
        self.clear_active();
    }
}

/// Ask a waiting `notify-send` to withdraw its notification (it does on SIGINT; a killed one leaves
/// it on screen with dead buttons), and kill it if it doesn't end.
fn close_notify_send(child: &mut Child) {
    use rustix::process::{Pid, Signal, kill_process};
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
        let _ = kill_process(pid, Signal::INT);
        for _ in 0..25 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Mode without layer-shell (GNOME, X11). On GNOME the Shell extension shows the border, the
/// status and the Allow/Deny card; without it, notifications do: tracks `(stopped, state)` transitions with 10 s idle
/// release debounce, periodic dead-PID pruning, `notify-send` action prompts for screen requests,
/// and `inotify` event-driven sleeping.
fn notify_loop(dir: PathBuf) -> Result<()> {
    let watcher = DirWatcher::new(&dir);
    let mut watch = Watch::new(dir.clone());
    let mut tracker = NotifyTracker::new();
    let mut notifier = Notifier::new();
    let mut done_notifier = DoneNotifier::default();
    let mut prompt_notifier = PromptNotifier::new(dir.clone());
    let mut last_prune = Instant::now();
    let mut last_done = None;
    let shell = (crate::backends::detect_compositor() == crate::backends::CompositorKind::Gnome)
        .then(|| shell_indicator::ShellIndicator::start(dir.clone()))
        .flatten();

    loop {
        notifier.reap();
        let Some(mut agg) = watch.poll() else {
            return Ok(());
        };
        let now = Instant::now();
        if last_prune.elapsed() >= PRUNE_INTERVAL {
            activity::prune_dead(&dir);
            last_prune = now;
        }
        let mut indicator_ages = false;
        if let Some(shell) = &shell {
            keep_finished(&mut last_done, &mut agg);
            let indicator = shell_indicator::Indicator::for_aggregate(&agg, activity::now_ms());
            indicator_ages = indicator.is_visible();
            shell.show(indicator);
        }
        let shell_shows = shell.as_ref().is_some_and(|s| s.is_active());
        let shell_asks = shell.as_ref().is_some_and(|s| s.shows_cards());
        prompt_notifier.update(prompt_to_show(&agg).filter(|_| !shell_asks), now);

        if let Some(msg) = done_notifier.update(&agg, activity::now_ms()) {
            notifier.send(&msg);
        }
        if let Some(msg) = tracker.update(&agg, now)
            && !shell_shows
        {
            notifier.send(msg);
        }

        let wait = if prompt_notifier.has_active_prompt() {
            Duration::from_millis(200)
        } else if watcher.is_active() {
            match tracker.pending_debounce_remaining(now) {
                Some(rem) => rem.min(IDLE_POLL_INTERVAL).max(Duration::from_millis(50)),
                None => IDLE_POLL_INTERVAL,
            }
        } else {
            FALLBACK_POLL_INTERVAL
        };
        // Countdowns and "quiet for" change without a state change.
        let wait = if indicator_ages {
            wait.min(STATUS_TICK_INTERVAL)
        } else {
            wait
        };

        if let Some(inot_fd) = watcher.fd.as_ref() {
            let ts = duration_to_timespec(wait);
            let mut fds = [PollFd::new(inot_fd, PollFlags::IN)];
            if matches!(rustix::event::poll(&mut fds, Some(&ts)), Ok(n) if n > 0) {
                watcher.drain();
            }
        } else {
            std::thread::sleep(wait);
        }
    }
}

/// Animation state machine for the simultaneous 4-side border emerge/retract.
#[derive(Debug, Clone, Copy, PartialEq)]
enum BorderAnim {
    Idle,
    Emerging {
        color: [u8; 3],
        started: Instant,
        from: f32,
        awaiting_configure: bool,
    },
    Steady {
        color: [u8; 3],
    },
    Retracting {
        color: [u8; 3],
        started: Instant,
        from: f32,
    },
}

impl BorderAnim {
    fn is_active(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn is_animating(&self) -> bool {
        matches!(self, Self::Emerging { .. } | Self::Retracting { .. })
    }

    fn progress(&self, now: Instant) -> f32 {
        match *self {
            Self::Idle => 0.0,
            Self::Steady { .. } => 1.0,
            Self::Emerging {
                started,
                from,
                awaiting_configure,
                ..
            } => {
                if awaiting_configure {
                    from
                } else {
                    let t =
                        now.duration_since(started).as_secs_f32() / EMERGE_DURATION.as_secs_f32();
                    from + (1.0 - from) * ease_out_cubic(t)
                }
            }
            Self::Retracting { started, from, .. } => {
                let t = now.duration_since(started).as_secs_f32() / RETRACT_DURATION.as_secs_f32();
                from * (1.0 - ease_out_cubic(t))
            }
        }
    }

    fn render_params(&self, now: Instant) -> Option<([u8; 3], f32, bool)> {
        match *self {
            Self::Idle => None,
            Self::Steady { color } => Some((color, 1.0, false)),
            Self::Emerging { color, .. } => Some((color, self.progress(now), true)),
            Self::Retracting { color, .. } => Some((color, self.progress(now), false)),
        }
    }

    fn set_target(&mut self, color: Option<[u8; 3]>, now: Instant, has_configured_surface: bool) {
        match color {
            Some(rgb) => match *self {
                Self::Idle => {
                    *self = Self::Emerging {
                        color: rgb,
                        started: now,
                        from: 0.0,
                        awaiting_configure: !has_configured_surface,
                    };
                }
                Self::Emerging {
                    started,
                    from,
                    awaiting_configure,
                    ..
                } => {
                    *self = Self::Emerging {
                        color: rgb,
                        started,
                        from,
                        awaiting_configure,
                    };
                }
                Self::Steady { .. } => {
                    *self = Self::Steady { color: rgb };
                }
                Self::Retracting { .. } => {
                    let cur = self.progress(now);
                    *self = Self::Emerging {
                        color: rgb,
                        started: now,
                        from: cur,
                        awaiting_configure: !has_configured_surface,
                    };
                }
            },
            None => match *self {
                Self::Idle | Self::Retracting { .. } => {}
                Self::Steady { color } | Self::Emerging { color, .. } => {
                    let cur = self.progress(now);
                    if cur <= 0.0 || !has_configured_surface {
                        *self = Self::Idle;
                    } else {
                        *self = Self::Retracting {
                            color,
                            started: now,
                            from: cur,
                        };
                    }
                }
            },
        }
    }

    fn on_first_configure(&mut self, now: Instant) {
        if let Self::Emerging {
            started,
            awaiting_configure,
            ..
        } = self
            && *awaiting_configure
        {
            *started = now;
            *awaiting_configure = false;
        }
    }

    /// Advance animation clocks; returns `true` when a retract completes and surfaces should be
    /// detached/cleared.
    fn advance(&mut self, now: Instant) -> bool {
        match *self {
            Self::Emerging {
                color,
                started,
                awaiting_configure,
                ..
            } => {
                if !awaiting_configure && now.duration_since(started) >= EMERGE_DURATION {
                    *self = Self::Steady { color };
                }
                false
            }
            Self::Retracting { started, .. } => {
                if now.duration_since(started) >= RETRACT_DURATION {
                    *self = Self::Idle;
                    return true;
                }
                false
            }
            Self::Idle | Self::Steady { .. } => false,
        }
    }
}

type DrawnKey = ([u8; 3], u32, (u32, u32), u32);

struct Surf {
    output: wl_output::WlOutput,
    edge: Edge,
    layer: LayerSurface,
    size: Option<(u32, u32)>,
    scale: i32,
    drawn: Option<DrawnKey>,
}

/// Pure ≤60 fps redraw coalescer for streaming companion-canvas updates.
#[derive(Debug, Clone)]
pub(crate) struct CanvasRedrawCoalescer {
    min_interval: Duration,
    last_draw: Option<Instant>,
    dirty: bool,
}

impl CanvasRedrawCoalescer {
    pub(crate) fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_draw: None,
            dirty: false,
        }
    }

    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Returns `true` when dirty and at least `min_interval` has passed since the last draw.
    pub(crate) fn take_due(&mut self, now: Instant) -> bool {
        if !self.dirty {
            return false;
        }
        if let Some(last) = self.last_draw
            && now.duration_since(last) < self.min_interval
        {
            return false;
        }
        self.dirty = false;
        self.last_draw = Some(now);
        true
    }

    /// Remaining wait until the next coalesced draw is due, if dirty.
    pub(crate) fn time_until_due(&self, now: Instant) -> Option<Duration> {
        if !self.dirty {
            return None;
        }
        let Some(last) = self.last_draw else {
            return Some(Duration::ZERO);
        };
        Some(self.min_interval.saturating_sub(now.duration_since(last)))
    }
}

struct CanvasClient {
    conn_id: u64,
    stream: StdUnixStream,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
}

/// Non-blocking single-threaded `overlay.sock` server multiplexed into `run_layer_shell`'s `poll`.
struct CanvasServer {
    listener: StdUnixListener,
    _guard: OverlaySocketGuard,
    expected_uid: u32,
    next_conn_id: u64,
    clients: Vec<CanvasClient>,
}

enum CanvasServerMsg {
    Command(u64, CanvasCommand),
    Disconnected(u64),
}

impl CanvasServer {
    fn bind(dir: &Path) -> Result<Self> {
        let (listener, guard) = bind_overlay_listener(dir)?;
        Ok(Self {
            listener,
            _guard: guard,
            expected_uid: activity::current_uid(),
            next_conn_id: 1,
            clients: Vec::new(),
        })
    }

    fn has_clients(&self) -> bool {
        !self.clients.is_empty()
    }

    fn accept_pending(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Err(err) = verify_peer_uid(&stream, self.expected_uid) {
                        eprintln!("linux-desktop-mcp overlay: {err:#}");
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let conn_id = self.next_conn_id;
                    self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);
                    self.clients.push(CanvasClient {
                        conn_id,
                        stream,
                        read_buf: Vec::with_capacity(4096),
                        write_buf: Vec::new(),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn queue_event(&mut self, conn_id: u64, ev: &CanvasEvent) {
        let Some(client) = self.clients.iter_mut().find(|c| c.conn_id == conn_id) else {
            return;
        };
        if let Ok(mut bytes) = serde_json::to_vec(ev) {
            bytes.push(b'\n');
            client.write_buf.extend_from_slice(&bytes);
        }
        self.flush_writes();
    }

    fn flush_writes(&mut self) {
        let mut dead = Vec::new();
        for c in &mut self.clients {
            while !c.write_buf.is_empty() {
                match c.stream.write(&c.write_buf) {
                    Ok(0) => {
                        dead.push(c.conn_id);
                        break;
                    }
                    Ok(n) => {
                        c.write_buf.drain(..n);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        dead.push(c.conn_id);
                        break;
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.clients.retain(|c| !dead.contains(&c.conn_id));
        }
    }

    fn drain_readable(&mut self) -> Vec<CanvasServerMsg> {
        let mut out = Vec::new();
        let mut closed = Vec::new();
        let mut tmp = [0u8; 8192];

        for c in &mut self.clients {
            let mut drop_conn = false;
            loop {
                match c.stream.read(&mut tmp) {
                    Ok(0) => {
                        drop_conn = true;
                        break;
                    }
                    Ok(n) => {
                        if c.read_buf.len() + n > MAX_CANVAS_LINE_BYTES {
                            drop_conn = true;
                            break;
                        }
                        c.read_buf.extend_from_slice(&tmp[..n]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        drop_conn = true;
                        break;
                    }
                }
            }

            while let Some(nl) = c.read_buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = c.read_buf.drain(..=nl).collect();
                let Ok(s) = std::str::from_utf8(&line) else {
                    continue;
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(cmd) = serde_json::from_str::<CanvasCommand>(trimmed) {
                    if matches!(cmd, CanvasCommand::Hello { .. }) {
                        if let Ok(mut ack) = serde_json::to_vec(&CanvasEvent::HelloOk {
                            version: CANVAS_PROTOCOL_VERSION,
                        }) {
                            ack.push(b'\n');
                            c.write_buf.extend_from_slice(&ack);
                        }
                    } else {
                        out.push(CanvasServerMsg::Command(c.conn_id, cmd));
                    }
                }
            }

            if drop_conn {
                closed.push(c.conn_id);
            }
        }

        if !closed.is_empty() {
            self.clients.retain(|c| !closed.contains(&c.conn_id));
            for id in closed {
                out.push(CanvasServerMsg::Disconnected(id));
            }
        }
        self.flush_writes();
        out
    }
}

type CanvasItemKey = (u64, u64, String);

struct CanvasItemEntry {
    key: CanvasItemKey,
    spec: CanvasItemSpec,
    layout: CanvasLayout,
}

type OutputPlacement = (wl_output::WlOutput, (i32, i32), (i32, i32));

/// How often the cursor position is read while canvas items are on screen (hover fade).
const HOVER_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Opacity of a canvas item while the pointer is over it (and not on one of its buttons), so the
/// user can see and click what is underneath.
const HOVER_FADE: f32 = 0.2;

/// Logical screen rectangle `(x, y, w, h)` of a layer surface of `size` on an output at `out`
/// (`(x, y, w, h)`), from its anchor and margins (`top, right, bottom, left`).
fn layer_surface_rect(
    out: (i32, i32, i32, i32),
    anchor: Anchor,
    margins: (i32, i32, i32, i32),
    size: (i32, i32),
) -> (i32, i32, i32, i32) {
    let (ox, oy, ow, oh) = out;
    let (mt, mr, mb, ml) = margins;
    let (w, h) = size;
    let x = if anchor.contains(Anchor::LEFT) {
        ox + ml
    } else if anchor.contains(Anchor::RIGHT) {
        ox + ow - mr - w
    } else {
        ox + (ow - w) / 2
    };
    let y = if anchor.contains(Anchor::TOP) {
        oy + mt
    } else if anchor.contains(Anchor::BOTTOM) {
        oy + oh - mb - h
    } else {
        oy + (oh - h) / 2
    };
    (x, y, w, h)
}

/// Scale a premultiplied ARGB8888 buffer's opacity by `f` (all four channels, since premultiplied).
fn fade_premultiplied(buf: &mut [u8], f: f32) {
    let f = f.clamp(0.0, 1.0);
    for b in buf.iter_mut() {
        *b = (f32::from(*b) * f).round() as u8;
    }
}

/// Hyprland's IPC socket, for the cursor position (`None` elsewhere: no hover fade there).
fn hypr_ipc_socket() -> Option<PathBuf> {
    let rt = std::env::var_os("XDG_RUNTIME_DIR")?;
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    if sig.is_empty() || sig.contains('/') || sig.contains("..") {
        return None;
    }
    let p = PathBuf::from(rt)
        .join("hypr")
        .join(sig)
        .join(".socket.sock");
    p.exists().then_some(p)
}

/// One request to Hyprland's IPC socket.
fn hypr_query(socket: &Path, command: &str) -> Option<String> {
    let mut s = StdUnixStream::connect(socket).ok()?;
    let t = Some(Duration::from_millis(60));
    s.set_read_timeout(t).ok()?;
    s.set_write_timeout(t).ok()?;
    s.write_all(command.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    Some(out)
}

/// Read the global cursor position from Hyprland (`cursorpos` answers `"x, y"`).
fn hypr_cursor_pos(socket: &Path) -> Option<(i32, i32)> {
    let out = hypr_query(socket, "cursorpos")?;
    let (x, y) = out.trim().split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// Where one screen's badge is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BadgePlace {
    spot: placement::Spot,
    /// Fits inside the gap around windows (see [`placement::SLIM_HEIGHT`]).
    slim: bool,
    /// Vertical margin for the slim and the normal badge.
    slim_margin: i32,
}

/// Which canvas items to put on screen. None while a screen-request prompt card is showing: canvas
/// surfaces share its layer and stack above it, so an agent could otherwise cover the card's reason
/// and steps with its own text while the user's click still lands on the real Allow button. Items
/// of a locked connection stay hidden too. Hidden items are kept and come back afterwards.
fn visible_canvas_keys<'a>(
    keys: impl Iterator<Item = &'a CanvasItemKey>,
    locked: &HashMap<u64, bool>,
    prompt_showing: bool,
) -> Vec<usize> {
    if prompt_showing {
        return Vec::new();
    }
    keys.enumerate()
        .filter(|(_, k)| !locked.get(&k.0).copied().unwrap_or(false))
        .map(|(i, _)| i)
        .collect()
}

struct DesiredCanvasSurf {
    key: CanvasItemKey,
    output: wl_output::WlOutput,
    anchor: Anchor,
    margins: (i32, i32, i32, i32),
    layout: CanvasLayout,
}

struct CanvasSurf {
    key: CanvasItemKey,
    output: wl_output::WlOutput,
    layer: LayerSurface,
    size: Option<(u32, u32)>,
    scale: i32,
    configured_dims: (u32, u32),
    margins: (i32, i32, i32, i32),
    anchor: Anchor,
}

/// One selectable row on the overlay's session-picker card, bound to its owning daemon's
/// daemon-issued single-use picker token.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PickerEntry {
    candidate: HandoverCandidate,
    token: String,
    created_ms: u64,
}

struct PromptSurf {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    size: Option<(u32, u32)>,
    scale: i32,
    top_margin: i32,
}

struct Overlay {
    dir: PathBuf,
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    pointer: Option<wl_pointer::WlPointer>,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    renderer: CanvasRenderer,
    surfaces: Vec<Surf>,
    closed_outputs: HashSet<wl_output::WlOutput>,
    anim: BorderAnim,
    /// Corner badges (one per output) for Background / Asking / Lease / Handover.
    badges: Vec<Surf>,
    badge_spec: Option<BadgeSpec>,
    /// Layout for an active handover badge (when `badge_spec.handover_daemon_pid.is_some()`).
    handover_badge_layout: Option<HandoverBadgeLayout>,
    badge_hovered: Option<wl_surface::WlSurface>,
    badge_pressed: Option<wl_surface::WlSurface>,
    /// Interactive prompt card (one per output) while a screen request is pending.
    prompts: Vec<PromptSurf>,
    active_prompt: Option<(PendingPrompt, PromptLayout)>,
    /// Interactive session-picker card (one per output) for `linux-desktop-mcp handover`.
    pickers: Vec<PromptSurf>,
    active_picker: Option<(Vec<PickerEntry>, PickerLayout)>,
    picker_hovered: Option<(wl_surface::WlSurface, PickerButton)>,
    picker_pressed: Option<(wl_surface::WlSurface, PickerButton)>,
    /// Request IDs already clicked locally so we never double-send before state refreshes.
    answered_request_id: Option<String>,
    /// Pointer hover and press state on the prompt surface.
    hovered_btn: Option<(wl_surface::WlSurface, PromptButton)>,
    pressed_btn: Option<(wl_surface::WlSurface, PromptButton)>,
    /// Last aggregate state (used for pulsing amber border & lease countdown ticks).
    last_agg: Aggregate,
    /// Last "finished" seen, shown out even if its server process exits right after.
    last_done: Option<LiveStatus>,
    pulse_origin: Instant,
    last_prompt_draw: Instant,
    /// Companion-canvas items (`overlay_*`) and their Wayland surfaces (kept strictly isolated
    /// from WP1's `prompts` and `active_prompt`).
    canvas_items: Vec<CanvasItemEntry>,
    canvas_surfaces: Vec<CanvasSurf>,
    canvas_locked: HashMap<u64, bool>,
    canvas_coalescer: CanvasRedrawCoalescer,
    canvas_hovered: Option<(wl_surface::WlSurface, CanvasButton)>,
    canvas_pressed: Option<(wl_surface::WlSurface, CanvasButton)>,
    /// Canvas items drawn faded because the pointer is over them (Hyprland only).
    canvas_faded: HashSet<CanvasItemKey>,
    last_hover_poll: Instant,
    hypr_socket: Option<PathBuf>,
    /// Chosen spot per screen while its badge is up.
    badge_places: HashMap<wl_output::WlOutput, BadgePlace>,
    badge_layouts: HashMap<wl_output::WlOutput, placement::Layout>,
    last_place_check: Instant,
    /// Badges drawn faded because the pointer is over them (Hyprland only).
    badge_faded: HashSet<wl_output::WlOutput>,
    pending_canvas_events: Vec<(u64, CanvasEvent)>,
}

fn run_layer_shell(dir: &Path) -> std::result::Result<(), Fallback> {
    let conn = Connection::connect_to_env()
        .map_err(|e| Fallback::Unsupported(format!("cannot connect to Wayland: {e}")))?;
    let (globals, mut queue) = registry_queue_init::<Overlay>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|e| Fallback::Unsupported(format!("wl_compositor unavailable: {e}")))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|_| Fallback::Unsupported("compositor lacks wlr-layer-shell".to_string()))?;
    let shm = Shm::bind(&globals, &qh)
        .map_err(|e| Fallback::Unsupported(format!("wl_shm unavailable: {e}")))?;
    let pool = SlotPool::new(64 * 1024, &shm).context("shm pool")?;

    let now = Instant::now();
    let mut state = Overlay {
        dir: dir.to_path_buf(),
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        pointer: None,
        compositor,
        layer_shell,
        shm,
        pool,
        renderer: CanvasRenderer::new(),
        surfaces: Vec::new(),
        closed_outputs: HashSet::new(),
        anim: BorderAnim::Idle,
        badges: Vec::new(),
        badge_spec: None,
        handover_badge_layout: None,
        badge_hovered: None,
        badge_pressed: None,
        prompts: Vec::new(),
        active_prompt: None,
        pickers: Vec::new(),
        active_picker: None,
        picker_hovered: None,
        picker_pressed: None,
        answered_request_id: None,
        hovered_btn: None,
        pressed_btn: None,
        last_agg: Aggregate::idle(),
        last_done: None,
        pulse_origin: now,
        last_prompt_draw: now,
        canvas_items: Vec::new(),
        canvas_surfaces: Vec::new(),
        canvas_locked: HashMap::new(),
        canvas_coalescer: CanvasRedrawCoalescer::new(CANVAS_FRAME_INTERVAL),
        canvas_hovered: None,
        canvas_pressed: None,
        canvas_faded: HashSet::new(),
        last_hover_poll: Instant::now(),
        hypr_socket: hypr_ipc_socket(),
        badge_places: HashMap::new(),
        badge_layouts: HashMap::new(),
        last_place_check: Instant::now(),
        badge_faded: HashSet::new(),
        pending_canvas_events: Vec::new(),
    };

    let mut canvas_server = match CanvasServer::bind(dir) {
        Ok(srv) => Some(srv),
        Err(err) => {
            eprintln!("linux-desktop-mcp overlay: overlay.sock unavailable ({err:#})");
            None
        }
    };

    let watcher = DirWatcher::new(dir);
    let mut watch = Watch::new(dir.to_path_buf());
    let mut last_prune = Instant::now();
    let mut last_state_check = Instant::now();
    let mut notifier = Notifier::new();
    let mut done_notifier = DoneNotifier::default();

    // Prime initial output list & immediately evaluate state so startup animation begins on frame 0.
    queue.dispatch_pending(&mut state).context("dispatch")?;
    if let Some(agg) = watch.poll() {
        state.apply_aggregate(agg, Instant::now(), &qh);
    } else {
        return Ok(());
    }

    loop {
        queue.dispatch_pending(&mut state).context("dispatch")?;
        if let Some(srv) = canvas_server.as_mut() {
            for (cid, ev) in state.pending_canvas_events.drain(..) {
                srv.queue_event(cid, &ev);
            }
            srv.flush_writes();
        }
        state.tick(Instant::now(), &qh);

        let need_flush = match queue.flush() {
            Ok(()) => false,
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                true
            }
            Err(e) => return Err(anyhow::Error::from(e).context("flush").into()),
        };

        let mut timeout = if state.anim.is_animating() {
            ANIM_FRAME_INTERVAL
        } else if state.is_pulsing() {
            PULSE_FRAME_INTERVAL
        } else if state.has_lease_countdown() {
            LEASE_TICK_INTERVAL
        } else if state.has_aging_status() {
            STATUS_TICK_INTERVAL
        } else if watcher.is_active() {
            IDLE_POLL_INTERVAL
        } else {
            FALLBACK_POLL_INTERVAL
        };
        if state.needs_hover_poll() {
            timeout = timeout.min(HOVER_POLL_INTERVAL);
        }
        if state.active_picker.is_some() {
            timeout = timeout.min(Duration::from_secs(1));
        }
        if let Some(canvas_wait) = state.canvas_coalescer.time_until_due(Instant::now()) {
            timeout = timeout.min(canvas_wait.max(Duration::from_millis(1)));
        }

        let mut inot_fired = false;
        let mut canvas_readable = false;
        if let Some(guard) = queue.prepare_read() {
            let ts = duration_to_timespec(timeout);
            let wl_flags = if need_flush {
                PollFlags::IN | PollFlags::OUT
            } else {
                PollFlags::IN
            };
            let (wl_readable, inot_hit, canvas_hit) = {
                let wl_fd = guard.connection_fd();
                let mut fds: Vec<PollFd<'_>> = Vec::with_capacity(
                    2 + canvas_server.as_ref().map_or(0, |s| 1 + s.clients.len()),
                );
                fds.push(PollFd::new(&wl_fd, wl_flags));
                let inot_idx = if let Some(inot_fd) = watcher.fd.as_ref() {
                    let idx = fds.len();
                    fds.push(PollFd::new(inot_fd, PollFlags::IN));
                    Some(idx)
                } else {
                    None
                };
                let canvas_start = fds.len();
                if let Some(srv) = canvas_server.as_ref() {
                    fds.push(PollFd::new(&srv.listener, PollFlags::IN));
                    for c in &srv.clients {
                        let flags = if c.write_buf.is_empty() {
                            PollFlags::IN
                        } else {
                            PollFlags::IN | PollFlags::OUT
                        };
                        fds.push(PollFd::new(&c.stream, flags));
                    }
                }
                if matches!(rustix::event::poll(&mut fds, Some(&ts)), Ok(n) if n > 0) {
                    let wl_r = fds[0]
                        .revents()
                        .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
                    let inot_r =
                        inot_idx.is_some_and(|idx| fds[idx].revents().contains(PollFlags::IN));
                    let canvas_r = fds[canvas_start..].iter().any(|fd| {
                        fd.revents().intersects(
                            PollFlags::IN | PollFlags::OUT | PollFlags::HUP | PollFlags::ERR,
                        )
                    });
                    (wl_r, inot_r, canvas_r)
                } else {
                    (false, false, false)
                }
            };

            if wl_readable {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(e))
                        if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        return Err(anyhow::Error::from(e).context("read wayland events").into());
                    }
                }
            } else {
                drop(guard);
            }

            if inot_hit {
                watcher.drain();
                inot_fired = true;
            }
            canvas_readable = canvas_hit;
        }

        if canvas_readable && let Some(srv) = canvas_server.as_mut() {
            srv.accept_pending();
            let msgs = srv.drain_readable();
            for msg in msgs {
                match msg {
                    CanvasServerMsg::Command(cid, cmd) => state.apply_canvas_command(cid, cmd),
                    CanvasServerMsg::Disconnected(cid) => state.clear_canvas_conn(cid),
                }
            }
        }

        queue.dispatch_pending(&mut state).context("dispatch")?;
        if let Some(srv) = canvas_server.as_mut() {
            for (cid, ev) in state.pending_canvas_events.drain(..) {
                srv.queue_event(cid, &ev);
            }
            srv.flush_writes();
        }

        let now = Instant::now();
        let poll_due = inot_fired
            || !watcher.is_active()
            || now.duration_since(last_state_check) >= IDLE_POLL_INTERVAL;
        if poll_due {
            last_state_check = now;
            if canvas_server
                .as_ref()
                .is_some_and(CanvasServer::has_clients)
            {
                watch.last_live = now;
            }
            let Some(agg) = watch.poll() else {
                state.clear_all_surfaces();
                let _ = queue.flush();
                return Ok(());
            };
            if last_prune.elapsed() >= PRUNE_INTERVAL {
                activity::prune_dead(dir);
                last_prune = now;
            }
            if let Some(msg) = done_notifier.update(&agg, activity::now_ms()) {
                notifier.send(&msg);
            }
            notifier.reap();
            state.apply_aggregate(agg, now, &qh);
        }

        state.tick(Instant::now(), &qh);
    }
}

impl Overlay {
    fn is_pulsing(&self) -> bool {
        !self.last_agg.stopped && self.last_agg.state == State::Asking
    }

    fn has_lease_countdown(&self) -> bool {
        !self.last_agg.stopped && self.last_agg.state == State::Lease
    }

    /// A thinking/finished status is showing: it ages without any state change.
    fn has_aging_status(&self) -> bool {
        !self.last_agg.stopped
            && self.last_agg.state == State::Idle
            && (self.badge_spec.is_some() || self.anim.is_active())
    }

    fn current_border_color(&self, now: Instant) -> Option<[u8; 3]> {
        if self.is_pulsing() {
            Some(pulse_amber(
                now.duration_since(self.pulse_origin).as_secs_f32(),
            ))
        } else {
            color_for(&self.last_agg, activity::now_ms())
        }
    }

    fn apply_aggregate(&mut self, mut agg: Aggregate, now: Instant, qh: &QueueHandle<Self>) {
        keep_finished(&mut self.last_done, &mut agg);
        let was_asking = self.is_pulsing();
        self.last_agg = agg;
        if self.is_pulsing() && !was_asking {
            self.pulse_origin = now;
        }
        // Reset optimistic answer tracking once the daemon moves past that request.
        if let Some(ref answered) = self.answered_request_id {
            let still_same = self
                .last_agg
                .pending_prompt
                .as_ref()
                .is_some_and(|p| &p.request_id == answered);
            if !still_same {
                self.answered_request_id = None;
            }
        }

        let border_color = self.current_border_color(now);
        self.update_target(border_color, now, qh);

        let now_wall = activity::now_ms();
        let spec = badge_spec_for(&self.last_agg, now_wall);
        self.update_badge(spec, qh);

        let prompt = prompt_to_show(&self.last_agg)
            .filter(|p| self.answered_request_id.as_deref() != Some(p.request_id.as_str()))
            .cloned();
        let card_was_showing = self.active_prompt.is_some() || self.active_picker.is_some();
        self.update_prompt(prompt, qh);

        let picker_entries = self.resolve_picker_entries(now_wall);
        self.update_picker(picker_entries, qh);

        let card_is_showing = self.active_prompt.is_some() || self.active_picker.is_some();
        if card_is_showing != card_was_showing {
            // Hide canvas items under any prompt/picker card / bring them back when it closes.
            self.canvas_coalescer.mark_dirty();
            self.sync_canvas_surfaces(qh);
        }
    }

    fn resolve_picker_entries(&self, now_wall: u64) -> Option<Vec<PickerEntry>> {
        if self.last_agg.stopped
            || self.last_agg.active_lease.is_some()
            || self.active_prompt.is_some()
        {
            return None;
        }
        let mut entries = Vec::new();
        for offer in &self.last_agg.pending_pickers {
            if now_wall.saturating_sub(offer.created_ms) > PICKER_TIMEOUT_MS
                || !activity::is_picker_offer_fresh(offer, now_wall)
            {
                continue;
            }
            for cand in &offer.candidates {
                let live = self.last_agg.handover_candidates.iter().any(|l| {
                    l.daemon_pid == cand.daemon_pid
                        && l.session_id == cand.session_id
                        && l.window_id == cand.window_id
                });
                if live {
                    entries.push(PickerEntry {
                        candidate: cand.clone(),
                        token: offer.token.clone(),
                        created_ms: offer.created_ms,
                    });
                }
            }
        }
        if entries.is_empty() {
            None
        } else {
            Some(entries)
        }
    }

    fn has_configured_surface(&self) -> bool {
        self.surfaces.iter().any(|s| s.size.is_some())
    }

    fn update_target(&mut self, color: Option<[u8; 3]>, now: Instant, qh: &QueueHandle<Self>) {
        let had_configured = self.has_configured_surface();
        self.anim.set_target(color, now, had_configured);

        if !self.anim.is_active() {
            self.clear_surfaces();
            return;
        }

        let outputs: Vec<_> = self.output_state.outputs().collect();
        for out in outputs {
            self.ensure_output_surfaces(&out, qh);
        }
        self.redraw_all(now);
    }

    fn tick(&mut self, now: Instant, qh: &QueueHandle<Self>) {
        self.update_hover_fade(now);
        self.check_badge_place(now, qh);
        if self.is_pulsing() {
            let amber = pulse_amber(now.duration_since(self.pulse_origin).as_secs_f32());
            let had_configured = self.has_configured_surface();
            self.anim.set_target(Some(amber), now, had_configured);
        }
        if self.has_aging_status() && !matches!(self.anim, BorderAnim::Retracting { .. }) {
            let color = self.current_border_color(now);
            let had_configured = self.has_configured_surface();
            self.anim.set_target(color, now, had_configured);
        }
        if self.has_lease_countdown() || self.has_aging_status() {
            let spec = badge_spec_for(&self.last_agg, activity::now_ms());
            if spec != self.badge_spec {
                self.update_badge(spec, qh);
            }
        }
        if let Some((entries, _)) = &self.active_picker {
            let now_wall = activity::now_ms();
            let any_fresh = entries
                .iter()
                .any(|e| now_wall.saturating_sub(e.created_ms) <= PICKER_TIMEOUT_MS);
            if !any_fresh {
                self.clear_pickers();
            }
        }
        if let Some((prompt, _)) = &self.active_prompt
            && prompt.deadline_ms.is_some()
            && now.duration_since(self.last_prompt_draw) >= PROMPT_BAR_INTERVAL
        {
            self.last_prompt_draw = now;
            self.redraw_all_prompts(now);
        }
        if self.canvas_coalescer.take_due(now) {
            self.sync_canvas_surfaces(qh);
        }
        if self.anim.advance(now) {
            self.clear_surfaces();
            return;
        }
        if !self.anim.is_active() {
            return;
        }
        let outputs: Vec<_> = self.output_state.outputs().collect();
        let borders = self.surfaces.len();
        for out in outputs {
            self.ensure_output_surfaces(&out, qh);
        }
        if self.surfaces.len() > borders && !self.badges.is_empty() {
            // A border drawn later would lie on top of a badge in the window gap.
            self.recreate_badges(qh);
        }
        self.redraw_all(now);
    }

    fn clear_all_surfaces(&mut self) {
        self.clear_surfaces();
        self.clear_badges();
        self.clear_prompts();
        self.clear_pickers();
        self.clear_canvas_surfaces();
    }

    fn clear_surfaces(&mut self) {
        for s in &self.surfaces {
            let wl = s.layer.wl_surface();
            wl.attach(None, 0, 0);
            wl.commit();
        }
        self.surfaces.clear();
    }

    fn clear_badges(&mut self) {
        for b in &self.badges {
            let wl = b.layer.wl_surface();
            wl.attach(None, 0, 0);
            wl.commit();
        }
        self.badges.clear();
        self.badge_places.clear();
        self.badge_faded.clear();
        self.handover_badge_layout = None;
        self.badge_hovered = None;
        self.badge_pressed = None;
    }

    fn clear_pickers(&mut self) {
        for p in &self.pickers {
            let wl = p.layer.wl_surface();
            wl.attach(None, 0, 0);
            wl.commit();
        }
        self.pickers.clear();
        self.active_picker = None;
        self.picker_hovered = None;
        self.picker_pressed = None;
        self.canvas_coalescer.mark_dirty();
    }

    fn clear_prompts(&mut self) {
        for p in &self.prompts {
            let wl = p.layer.wl_surface();
            wl.attach(None, 0, 0);
            wl.commit();
        }
        self.prompts.clear();
        self.active_prompt = None;
        self.hovered_btn = None;
        self.pressed_btn = None;
        // Canvas items hidden under the card come back on the next frame, whichever path closed it
        // (an Allow/Deny click clears the card before the daemon's state catches up).
        self.canvas_coalescer.mark_dirty();
    }

    fn clear_canvas_surfaces(&mut self) {
        for c in &self.canvas_surfaces {
            let wl = c.layer.wl_surface();
            wl.attach(None, 0, 0);
            wl.commit();
        }
        self.canvas_surfaces.clear();
        self.canvas_hovered = None;
        self.canvas_pressed = None;
    }

    fn clear_canvas_conn(&mut self, conn_id: u64) {
        self.canvas_locked.remove(&conn_id);
        let before = self.canvas_items.len();
        self.canvas_items.retain(|e| e.key.0 != conn_id);
        if self.canvas_items.len() != before {
            self.canvas_coalescer.mark_dirty();
        }
    }

    fn layout_canvas_spec(&mut self, spec: &CanvasItemSpec) -> CanvasLayout {
        match &spec.kind {
            CanvasItemKind::Bubble(b) => self.renderer.layout_bubble(b),
            CanvasItemKind::Text(t) => self.renderer.layout_text_card(t),
            CanvasItemKind::Image(img) => self.renderer.layout_image_card(img),
            CanvasItemKind::Draw(d) => self.renderer.layout_draw(d),
        }
    }

    fn apply_canvas_command(&mut self, conn_id: u64, cmd: CanvasCommand) {
        match cmd {
            CanvasCommand::Hello { .. } => {}
            CanvasCommand::Upsert { item } => {
                let key = (conn_id, item.session_id, item.id.clone());
                let layout = self.layout_canvas_spec(&item);
                if let Some(existing) = self.canvas_items.iter_mut().find(|e| e.key == key) {
                    existing.spec = item;
                    existing.layout = layout;
                } else {
                    self.canvas_items.push(CanvasItemEntry {
                        key,
                        spec: item,
                        layout,
                    });
                }
                self.canvas_coalescer.mark_dirty();
            }
            CanvasCommand::Remove { session_id, id } => {
                let key = (conn_id, session_id, id);
                let before = self.canvas_items.len();
                self.canvas_items.retain(|e| e.key != key);
                if self.canvas_items.len() != before {
                    self.canvas_coalescer.mark_dirty();
                }
            }
            CanvasCommand::ClearSession { session_id } => {
                let before = self.canvas_items.len();
                self.canvas_items
                    .retain(|e| !(e.key.0 == conn_id && e.key.1 == session_id));
                if self.canvas_items.len() != before {
                    self.canvas_coalescer.mark_dirty();
                }
            }
            CanvasCommand::SetLocked { locked } => {
                let prev = self.canvas_locked.insert(conn_id, locked).unwrap_or(false);
                if prev != locked {
                    self.canvas_coalescer.mark_dirty();
                }
            }
        }
    }

    fn canvas_anchor_for(spec: &CanvasItemSpec, layout: &CanvasLayout) -> CanvasAnchor {
        match &spec.kind {
            CanvasItemKind::Bubble(b) => b.anchor.clone(),
            CanvasItemKind::Text(t) => t.anchor.clone(),
            CanvasItemKind::Image(img) => CanvasAnchor::Point { x: img.x, y: img.y },
            CanvasItemKind::Draw(_) => CanvasAnchor::Point {
                x: layout.origin.0,
                y: layout.origin.1,
            },
        }
    }

    fn pick_output_for_point(
        &self,
        outputs: &[wl_output::WlOutput],
        x: i32,
        y: i32,
    ) -> Option<OutputPlacement> {
        let mut fallback = None;
        for out in outputs {
            if self.closed_outputs.contains(out) {
                continue;
            }
            let info = self.output_state.info(out);
            let pos = info
                .as_ref()
                .and_then(|i| i.logical_position)
                .unwrap_or((0, 0));
            let sz = info
                .as_ref()
                .and_then(|i| i.logical_size)
                .unwrap_or((1920, 1080));
            if fallback.is_none() {
                fallback = Some((out.clone(), pos, sz));
            }
            if x >= pos.0 && y >= pos.1 && x < pos.0 + sz.0 && y < pos.1 + sz.1 {
                return Some((out.clone(), pos, sz));
            }
        }
        fallback
    }

    fn sync_canvas_surfaces(&mut self, qh: &QueueHandle<Self>) {
        // Determine visible items (none while a prompt or picker card shows; not those of locked connections).
        let visible_indices = visible_canvas_keys(
            self.canvas_items.iter().map(|e| &e.key),
            &self.canvas_locked,
            self.active_prompt.is_some() || self.active_picker.is_some(),
        );

        if visible_indices.is_empty() {
            self.clear_canvas_surfaces();
            return;
        }

        let outputs: Vec<_> = self
            .output_state
            .outputs()
            .filter(|o| !self.closed_outputs.contains(o))
            .collect();
        if outputs.is_empty() {
            return;
        }

        // Compute desired canvas surface placements.
        let mut desired: Vec<DesiredCanvasSurf> = Vec::new();
        let mut corner_bottom_offset: i32 = CANVAS_CORNER_MARGIN;

        for idx in visible_indices {
            let entry = &self.canvas_items[idx];
            let layout = entry.layout.clone();
            let key = entry.key.clone();
            match Self::canvas_anchor_for(&entry.spec, &layout) {
                CanvasAnchor::Corner => {
                    let margins = (0, CANVAS_CORNER_MARGIN, corner_bottom_offset, 0);
                    corner_bottom_offset += layout.height as i32 + CANVAS_STACK_GAP;
                    for out in &outputs {
                        desired.push(DesiredCanvasSurf {
                            key: key.clone(),
                            output: out.clone(),
                            anchor: Anchor::BOTTOM | Anchor::RIGHT,
                            margins,
                            layout: layout.clone(),
                        });
                    }
                }
                CanvasAnchor::Point { x, y } => {
                    if let Some((out, (ox, oy), (ow, oh))) =
                        self.pick_output_for_point(&outputs, x, y)
                    {
                        let lx = (x - ox).clamp(0, (ow - layout.width as i32).max(0));
                        let ly = (y - oy).clamp(0, (oh - layout.height as i32).max(0));
                        desired.push(DesiredCanvasSurf {
                            key,
                            output: out,
                            anchor: Anchor::TOP | Anchor::LEFT,
                            margins: (ly, 0, 0, lx),
                            layout,
                        });
                    }
                }
                CanvasAnchor::NearRect {
                    x,
                    y,
                    width,
                    height,
                    side,
                } => {
                    let (px, py) = match side {
                        AnchorSide::Below => (x, y + height as i32 + 8),
                        AnchorSide::Above => (x, y - layout.height as i32 - 8),
                        AnchorSide::Right => (x + width as i32 + 8, y),
                        AnchorSide::Left => (x - layout.width as i32 - 8, y),
                    };
                    if let Some((out, (ox, oy), (ow, oh))) =
                        self.pick_output_for_point(&outputs, px, py)
                    {
                        let lx = (px - ox).clamp(8, (ow - layout.width as i32 - 8).max(8));
                        let ly = (py - oy).clamp(8, (oh - layout.height as i32 - 8).max(8));
                        desired.push(DesiredCanvasSurf {
                            key,
                            output: out,
                            anchor: Anchor::TOP | Anchor::LEFT,
                            margins: (ly, 0, 0, lx),
                            layout,
                        });
                    }
                }
            }
        }

        // Detach and remove surfaces no longer desired.
        let mut kept = Vec::with_capacity(self.canvas_surfaces.len());
        for surf in self.canvas_surfaces.drain(..) {
            let still_wanted = desired
                .iter()
                .any(|d| d.key == surf.key && d.output == surf.output);
            if still_wanted {
                kept.push(surf);
            } else {
                let wl = surf.layer.wl_surface();
                wl.attach(None, 0, 0);
                wl.commit();
            }
        }
        self.canvas_surfaces = kept;

        // Create missing surfaces or update existing ones in place.
        for DesiredCanvasSurf {
            key,
            output: out,
            anchor,
            margins,
            layout,
        } in desired
        {
            let Ok(region) = Region::new(&self.compositor) else {
                continue;
            };
            for r in layout.input_rects() {
                region.add(r.x, r.y, r.width, r.height);
            }
            if let Some(s_idx) = self
                .canvas_surfaces
                .iter()
                .position(|s| s.key == key && s.output == out)
            {
                let mut need_commit_only = false;
                {
                    let surf = &mut self.canvas_surfaces[s_idx];
                    surf.layer.set_input_region(Some(region.wl_region()));
                    if surf.anchor != anchor {
                        surf.anchor = anchor;
                        surf.layer.set_anchor(anchor);
                        need_commit_only = true;
                    }
                    if surf.margins != margins {
                        surf.margins = margins;
                        surf.layer
                            .set_margin(margins.0, margins.1, margins.2, margins.3);
                        need_commit_only = true;
                    }
                    if surf.configured_dims != (layout.width, layout.height) {
                        surf.configured_dims = (layout.width, layout.height);
                        surf.layer.set_size(layout.width, layout.height);
                        surf.size = None;
                        surf.layer.commit();
                        continue;
                    }
                }
                if self.canvas_surfaces[s_idx].size.is_some() {
                    self.draw_canvas_surface(s_idx);
                } else if need_commit_only {
                    self.canvas_surfaces[s_idx].layer.commit();
                }
            } else {
                let scale = self
                    .output_state
                    .info(&out)
                    .map_or(1, |i| i.scale_factor.max(1));
                let surface = self.compositor.create_surface(qh);
                let layer = self.layer_shell.create_layer_surface(
                    qh,
                    surface,
                    Layer::Overlay,
                    Some("linux-desktop-mcp-canvas"),
                    Some(&out),
                );
                layer.set_anchor(anchor);
                layer.set_size(layout.width, layout.height);
                layer.set_margin(margins.0, margins.1, margins.2, margins.3);
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                layer.set_input_region(Some(region.wl_region()));
                layer.commit();
                self.canvas_surfaces.push(CanvasSurf {
                    key,
                    output: out,
                    layer,
                    size: None,
                    scale,
                    configured_dims: (layout.width, layout.height),
                    margins,
                    anchor,
                });
            }
        }
    }

    /// Fade canvas items under the pointer (unless it is on one of their buttons); redraw the
    /// ones whose state changed. Polls the cursor only while canvas items are on screen.
    /// A normal-size badge covers part of a window, so it fades under the pointer like canvas
    /// items. The slim one covers nothing, and the handover badge has a button.
    fn badge_can_fade(&self, output: &wl_output::WlOutput) -> bool {
        self.handover_badge_layout.is_none()
            && self.badge_places.get(output).is_some_and(|p| !p.slim)
    }

    fn needs_hover_poll(&self) -> bool {
        self.hypr_socket.is_some()
            && (!self.canvas_surfaces.is_empty()
                || self.badges.iter().any(|b| self.badge_can_fade(&b.output)))
    }

    fn update_hover_fade(&mut self, now: Instant) {
        if self.canvas_surfaces.is_empty() {
            self.canvas_faded.clear();
        }
        if !self.needs_hover_poll() {
            return;
        }
        let Some(sock) = self.hypr_socket.clone() else {
            return;
        };
        if now.duration_since(self.last_hover_poll) < HOVER_POLL_INTERVAL {
            return;
        }
        self.last_hover_poll = now;
        let Some((cx, cy)) = hypr_cursor_pos(&sock) else {
            return;
        };
        let mut faded_badges = HashSet::new();
        for b in &self.badges {
            let Some((w, h)) = b.size else { continue };
            let Some(info) = self.output_state.info(&b.output) else {
                continue;
            };
            let (Some((ox, oy)), Some(out), Some(place)) = (
                info.logical_position,
                info.logical_size,
                self.badge_places.get(&b.output),
            ) else {
                continue;
            };
            if !self.badge_can_fade(&b.output) {
                continue;
            }
            let screen = placement::Layout {
                size: out,
                ..placement::Layout::default()
            };
            let layout = self.badge_layouts.get(&b.output).unwrap_or(&screen);
            let (x, y, w, h) = layout.badge_rect(place.spot, (w, h), false);
            let (x, y) = (x + ox, y + oy);
            if cx >= x && cx < x + w && cy >= y && cy < y + h {
                faded_badges.insert(b.output.clone());
            }
        }
        if faded_badges != self.badge_faded {
            self.badge_faded = faded_badges;
            for i in 0..self.badges.len() {
                self.draw_badge(i);
            }
        }
        let mut faded = HashSet::new();
        for surf in &self.canvas_surfaces {
            let Some((w, h)) = surf.size else { continue };
            let Some(info) = self.output_state.info(&surf.output) else {
                continue;
            };
            let (Some((ox, oy)), Some((ow, oh))) = (info.logical_position, info.logical_size)
            else {
                continue;
            };
            let (x, y, w, h) = layer_surface_rect(
                (ox, oy, ow, oh),
                surf.anchor,
                surf.margins,
                (w as i32, h as i32),
            );
            let on_button = self
                .canvas_hovered
                .as_ref()
                .is_some_and(|(s, _)| s == surf.layer.wl_surface());
            if !on_button && cx >= x && cx < x + w && cy >= y && cy < y + h {
                faded.insert(surf.key.clone());
            }
        }
        if faded == self.canvas_faded {
            return;
        }
        let changed: Vec<CanvasItemKey> = faded
            .symmetric_difference(&self.canvas_faded)
            .cloned()
            .collect();
        self.canvas_faded = faded;
        for i in 0..self.canvas_surfaces.len() {
            if changed.contains(&self.canvas_surfaces[i].key) {
                self.draw_canvas_surface(i);
            }
        }
    }

    fn draw_canvas_surface(&mut self, s_idx: usize) {
        let Some(surf) = self.canvas_surfaces.get(s_idx) else {
            return;
        };
        let Some((w, h)) = surf.size else { return };
        let key = surf.key.clone();
        let Some(entry) = self.canvas_items.iter().find(|e| e.key == key) else {
            return;
        };
        let layout = entry.layout.clone();
        let spec = entry.spec.clone();
        if w != layout.width || h != layout.height {
            return;
        }
        let scale = if surf.scale > 1 && surf.layer.set_buffer_scale(surf.scale as u32).is_ok() {
            surf.scale as u32
        } else {
            1
        };
        let (bw, bh) = (w * scale, h * scale);
        let (Ok(bw_i), Ok(bh_i)) = (i32::try_from(bw), i32::try_from(bh)) else {
            return;
        };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(bw_i, bh_i, bw_i * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let hovered = self.canvas_hovered.as_ref().and_then(|(s, btn)| {
            (s == self.canvas_surfaces[s_idx].layer.wl_surface()).then_some(*btn)
        });
        match &spec.kind {
            CanvasItemKind::Bubble(b) => {
                self.renderer
                    .render_bubble(canvas, &layout, scale, b, hovered);
            }
            CanvasItemKind::Text(t) => {
                self.renderer
                    .render_text_card(canvas, &layout, scale, t, hovered);
            }
            CanvasItemKind::Image(img) => {
                self.renderer
                    .render_image_card(canvas, &layout, scale, img, hovered);
            }
            CanvasItemKind::Draw(d) => {
                self.renderer.render_draw(canvas, &layout, scale, d);
            }
        }
        if hovered.is_none() && self.canvas_faded.contains(&key) {
            fade_premultiplied(canvas, HOVER_FADE);
        }
        let surf = &self.canvas_surfaces[s_idx];
        let wl = surf.layer.wl_surface();
        wl.damage_buffer(0, 0, bw_i, bh_i);
        if buffer.attach_to(wl).is_ok() {
            surf.layer.commit();
        }
    }

    /// Dispatch a button click on a companion-canvas surface.
    /// Strictly isolated from WP1's `approve-<pid>.sock`: sends only `CanvasEvent` over
    /// `overlay.sock` back to the owning daemon connection.
    fn handle_canvas_click(&mut self, key: CanvasItemKey, button: CanvasButton) {
        let Some(entry) = self.canvas_items.iter().find(|e| e.key == key) else {
            return;
        };
        let (conn_id, session_id, id) = key.clone();
        let ev = match button {
            CanvasButton::Dismiss => CanvasEvent::Dismissed { session_id, id },
            CanvasButton::Stop => CanvasEvent::Stop { session_id, id },
            CanvasButton::Choice(idx) => {
                let label = match &entry.spec.kind {
                    CanvasItemKind::Bubble(b) => b.choices.get(idx).cloned(),
                    CanvasItemKind::Text(_)
                    | CanvasItemKind::Image(_)
                    | CanvasItemKind::Draw(_) => None,
                };
                let Some(choice) = label else {
                    return;
                };
                CanvasEvent::Choice {
                    session_id,
                    id,
                    choice,
                }
            }
        };
        self.pending_canvas_events.push((conn_id, ev));
        self.canvas_items.retain(|e| e.key != key);
        self.canvas_coalescer.mark_dirty();
    }

    fn ensure_output_surfaces(&mut self, output: &wl_output::WlOutput, qh: &QueueHandle<Self>) {
        if self.closed_outputs.contains(output) {
            return;
        }
        let scale = self
            .output_state
            .info(output)
            .map_or(1, |i| i.scale_factor.max(1));

        for edge in Edge::ALL {
            if self
                .surfaces
                .iter()
                .any(|s| &s.output == output && s.edge == edge)
            {
                continue;
            }
            let region = match Region::new(&self.compositor) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!(
                        "linux-desktop-mcp overlay: input region failed ({err}); aborting surface creation"
                    );
                    return;
                }
            };

            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("linux-desktop-mcp-overlay"),
                Some(output),
            );
            match edge {
                Edge::Top => {
                    layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
                    layer.set_size(0, BORDER_PX);
                    layer.set_margin(0, 0, 0, 0);
                }
                Edge::Bottom => {
                    layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
                    layer.set_size(0, BORDER_PX);
                    layer.set_margin(0, 0, 0, 0);
                }
                Edge::Left => {
                    layer.set_anchor(Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM);
                    layer.set_size(BORDER_PX, 0);
                    layer.set_margin(BORDER_PX as i32, 0, BORDER_PX as i32, 0);
                }
                Edge::Right => {
                    layer.set_anchor(Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM);
                    layer.set_size(BORDER_PX, 0);
                    layer.set_margin(BORDER_PX as i32, 0, BORDER_PX as i32, 0);
                }
            }
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_input_region(Some(region.wl_region()));
            layer.commit();

            self.surfaces.push(Surf {
                output: output.clone(),
                edge,
                layer,
                size: None,
                scale,
                drawn: None,
            });
        }
    }

    fn update_badge(&mut self, spec: Option<BadgeSpec>, qh: &QueueHandle<Self>) {
        let Some(spec) = spec else {
            self.badge_spec = None;
            self.clear_badges();
            return;
        };
        let ho_layout = spec
            .handover_daemon_pid
            .is_some()
            .then(|| self.renderer.layout_handover_badge(&spec.text));
        let (normal, slim) = match &ho_layout {
            Some(l) => ((l.width, l.height), (l.width, l.height)),
            None => (
                self.renderer.measure_badge(&spec.text, false),
                self.renderer.measure_badge(&spec.text, true),
            ),
        };
        let handover = ho_layout.is_some();
        let changed =
            self.badge_spec.as_ref() != Some(&spec) || self.handover_badge_layout != ho_layout;
        self.badge_spec = Some(spec);
        self.handover_badge_layout = ho_layout.clone();

        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            if self.closed_outputs.contains(&output) {
                continue;
            }
            let place = match self.badge_places.get(&output) {
                Some(p) => *p,
                None => self.place_badge(&output, normal),
            };
            let (w, h) = if place.slim { slim } else { normal };
            let margin = if place.slim && !handover {
                place.slim_margin
            } else {
                placement::default_margin()
            };
            let Ok(region) = Region::new(&self.compositor) else {
                return;
            };
            // Input region = Take back button ONLY during handover; completely click-through otherwise.
            if let Some(ref hl) = ho_layout {
                region.add(
                    hl.takeback_rect.x,
                    hl.takeback_rect.y,
                    hl.takeback_rect.width,
                    hl.takeback_rect.height,
                );
            }
            if let Some(idx) = self.badges.iter().position(|b| b.output == output) {
                if changed {
                    self.badges[idx]
                        .layer
                        .set_input_region(Some(region.wl_region()));
                    let prev_size = self.badges[idx].size;
                    if prev_size != Some((w, h)) {
                        let side = placement::default_margin();
                        self.badges[idx]
                            .layer
                            .set_margin(margin, side, margin, side);
                        self.badges[idx].layer.set_size(w, h);
                        self.badges[idx].layer.commit();
                    } else {
                        self.draw_badge(idx);
                    }
                }
                continue;
            }
            let scale = self
                .output_state
                .info(&output)
                .map_or(1, |i| i.scale_factor.max(1));
            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("linux-desktop-mcp-badge"),
                Some(&output),
            );
            let mut anchor = if place.spot.is_top() {
                Anchor::TOP
            } else {
                Anchor::BOTTOM
            };
            if place.spot.is_left() {
                anchor |= Anchor::LEFT;
            } else if place.spot.is_right() {
                anchor |= Anchor::RIGHT;
            }
            layer.set_anchor(anchor);
            layer.set_size(w, h);
            let side = placement::default_margin();
            layer.set_margin(margin, side, margin, side);
            // 0: next to bars that reserve space, not on top of them.
            layer.set_exclusive_zone(0);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_input_region(Some(region.wl_region()));
            layer.commit();
            self.badges.push(Surf {
                output,
                edge: Edge::Top,
                layer,
                size: None,
                scale,
                drawn: None,
            });
        }
    }

    /// The screen's layout from Hyprland (`None` on other compositors).
    fn hypr_layout(&self, output: &str) -> Option<placement::Layout> {
        let sock = self.hypr_socket.as_deref()?;
        placement::Layout::from_hyprland(
            output,
            &hypr_query(sock, "j/monitors")?,
            &hypr_query(sock, "j/layers")?,
            &hypr_query(sock, "j/getoption general:gaps_out")?,
        )
    }

    /// Choose the badge's spot on `output` and remember it (see [`placement`]).
    fn place_badge(&mut self, output: &wl_output::WlOutput, size: (u32, u32)) -> BadgePlace {
        let path = placement::Memory::path();
        let mut memory = placement::Memory::load(&path);
        let name = self.output_state.info(output).and_then(|i| i.name);
        let layout = name.as_deref().and_then(|n| self.hypr_layout(n));
        let place = match (&name, &layout) {
            (Some(name), Some(layout)) => {
                let (spot, learned) = memory.choose(name, layout, size);
                if learned && let Err(err) = memory.save(&path) {
                    eprintln!("linux-desktop-mcp overlay: badge spot not saved ({err:#})");
                }
                BadgePlace {
                    spot,
                    slim: layout.fits_gap(spot),
                    slim_margin: layout.margin(spot, true),
                }
            }
            _ => BadgePlace {
                spot: memory.fixed.unwrap_or(placement::Spot::ORDER[0]),
                slim: false,
                slim_margin: 0,
            },
        };
        self.badge_places.insert(output.clone(), place);
        if let Some(layout) = layout {
            self.badge_layouts.insert(output.clone(), layout);
        }
        place
    }

    /// Move the badge if a notification or panel showed up in its spot (then it stays moved).
    fn check_badge_place(&mut self, now: Instant, qh: &QueueHandle<Self>) {
        if self.badges.is_empty()
            || self.hypr_socket.is_none()
            || now.duration_since(self.last_place_check) < PLACE_CHECK_INTERVAL
        {
            return;
        }
        self.last_place_check = now;
        let current: Vec<_> = self
            .badges
            .iter()
            .filter_map(|b| Some((b.output.clone(), b.size?)))
            .collect();
        let mut moved = false;
        for (output, size) in current {
            let old = self.badge_places.get(&output).copied();
            moved |= old != Some(self.place_badge(&output, size));
        }
        if moved {
            self.recreate_badges(qh);
        }
    }

    fn recreate_badges(&mut self, qh: &QueueHandle<Self>) {
        let places = std::mem::take(&mut self.badge_places);
        let spec = self.badge_spec.take();
        self.clear_badges();
        self.badge_places = places;
        self.update_badge(spec, qh);
    }

    fn draw_badge(&mut self, idx: usize) {
        let Some(spec) = self.badge_spec.clone() else {
            return;
        };
        let b = &self.badges[idx];
        let Some((w, h)) = b.size else { return };
        let scale = if b.scale > 1 && b.layer.set_buffer_scale(b.scale as u32).is_ok() {
            b.scale as u32
        } else {
            1
        };
        let (bw, bh) = (w * scale, h * scale);
        let (Ok(bw_i), Ok(bh_i)) = (i32::try_from(bw), i32::try_from(bh)) else {
            return;
        };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(bw_i, bh_i, bw_i * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        if let Some(ref hl) = self.handover_badge_layout
            && w == hl.width
            && h == hl.height
        {
            let hovered = self
                .badge_hovered
                .as_ref()
                .is_some_and(|s| s == self.badges[idx].layer.wl_surface());
            self.renderer
                .render_handover_badge(canvas, hl, scale, spec.rgb, &spec.text, hovered);
        } else {
            self.renderer
                .render_badge(canvas, bw, bh, scale, spec.rgb, &spec.text);
            if self.badge_faded.contains(&self.badges[idx].output) {
                fade_premultiplied(canvas, HOVER_FADE);
            }
        }
        let b = &mut self.badges[idx];
        let wl = b.layer.wl_surface();
        wl.damage_buffer(0, 0, bw_i, bh_i);
        if buffer.attach_to(wl).is_ok() {
            b.layer.commit();
            b.drawn = Some((spec.rgb, 0, (w, h), scale));
        }
    }

    fn handle_takeback_click(&mut self) {
        let Some(daemon_pid) = self.badge_spec.as_ref().and_then(|s| s.handover_daemon_pid) else {
            return;
        };
        if let Err(err) = crate::mcp::screen_request::send_takeback(&self.dir, daemon_pid) {
            eprintln!("linux-desktop-mcp overlay: failed sending takeback: {err:#}");
        }
    }

    fn update_prompt(&mut self, prompt: Option<PendingPrompt>, qh: &QueueHandle<Self>) {
        let Some(prompt) = prompt else {
            self.clear_prompts();
            return;
        };
        let same_prompt = self
            .active_prompt
            .as_ref()
            .is_some_and(|(cur, _)| cur == &prompt);
        if !same_prompt {
            self.clear_prompts();
            let layout = self.renderer.layout_prompt(&prompt);
            self.active_prompt = Some((prompt, layout));
        }
        let Some((_, layout)) = self.active_prompt.as_ref().cloned() else {
            return;
        };

        let top_margin = if self.handover_badge_layout.is_some() {
            88
        } else {
            PROMPT_TOP_MARGIN
        };

        // Reposition any already-open prompt surfaces if the handover badge appeared or disappeared
        // while the prompt stayed open.
        for p in &mut self.prompts {
            if p.top_margin != top_margin {
                p.top_margin = top_margin;
                p.layer.set_margin(top_margin, BADGE_MARGIN, 0, 0);
                p.layer.commit();
            }
        }

        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            if self.closed_outputs.contains(&output)
                || self.prompts.iter().any(|p| p.output == output)
            {
                continue;
            }
            // Input region covers ONLY the buttons; the rest is click-through.
            let Ok(region) = Region::new(&self.compositor) else {
                return;
            };
            for r in layout.input_rects() {
                region.add(r.x, r.y, r.width, r.height);
            }
            let scale = self
                .output_state
                .info(&output)
                .map_or(1, |i| i.scale_factor.max(1));
            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("linux-desktop-mcp-prompt"),
                Some(&output),
            );
            layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
            layer.set_size(layout.width, layout.height);
            layer.set_margin(top_margin, BADGE_MARGIN, 0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_input_region(Some(region.wl_region()));
            layer.commit();
            self.prompts.push(PromptSurf {
                output,
                layer,
                size: None,
                scale,
                top_margin,
            });
        }
    }

    fn redraw_all_prompts(&mut self, now: Instant) {
        for i in 0..self.prompts.len() {
            self.draw_prompt(i, now);
        }
    }

    fn draw_prompt(&mut self, idx: usize, now: Instant) {
        let Some((prompt, layout)) = self.active_prompt.clone() else {
            return;
        };
        let p = &self.prompts[idx];
        let Some((w, h)) = p.size else { return };
        if w != layout.width || h != layout.height {
            return;
        }
        let scale = if p.scale > 1 && p.layer.set_buffer_scale(p.scale as u32).is_ok() {
            p.scale as u32
        } else {
            1
        };
        let (bw, bh) = (w * scale, h * scale);
        let (Ok(bw_i), Ok(bh_i)) = (i32::try_from(bw), i32::try_from(bh)) else {
            return;
        };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(bw_i, bh_i, bw_i * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let hovered = self
            .hovered_btn
            .as_ref()
            .and_then(|(s, btn)| (s == self.prompts[idx].layer.wl_surface()).then_some(*btn));
        let remaining = deadline_progress(&prompt, activity::now_ms());
        let border_rgb = pulse_amber(now.duration_since(self.pulse_origin).as_secs_f32());
        self.renderer.render_prompt(
            canvas, &layout, scale, &prompt, remaining, hovered, border_rgb,
        );
        let p = &self.prompts[idx];
        let wl = p.layer.wl_surface();
        wl.damage_buffer(0, 0, bw_i, bh_i);
        if buffer.attach_to(wl).is_ok() {
            p.layer.commit();
        }
    }

    fn handle_prompt_click(&mut self, button: PromptButton) {
        let Some((prompt, _)) = self.active_prompt.clone() else {
            return;
        };
        let decision = match button {
            PromptButton::Allow => "allow",
            PromptButton::Handover => "handover",
            PromptButton::Deny => "deny",
        };
        self.answered_request_id = Some(prompt.request_id.clone());
        self.clear_prompts();
        if let Err(err) = crate::mcp::screen_request::send_prompt_action(
            &self.dir,
            prompt.daemon_pid,
            &prompt.request_id,
            decision,
        ) {
            eprintln!("linux-desktop-mcp overlay: failed sending screen approval: {err:#}");
        }
    }

    fn update_picker(&mut self, entries: Option<Vec<PickerEntry>>, qh: &QueueHandle<Self>) {
        let Some(entries) = entries else {
            self.clear_pickers();
            return;
        };
        let same = self
            .active_picker
            .as_ref()
            .is_some_and(|(cur, _)| cur == &entries);
        if !same {
            self.clear_pickers();
            let cands: Vec<HandoverCandidate> =
                entries.iter().map(|e| e.candidate.clone()).collect();
            let layout = self.renderer.layout_picker(&cands);
            self.active_picker = Some((entries, layout));
        }
        let Some((_, layout)) = self.active_picker.as_ref().cloned() else {
            return;
        };

        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            if self.closed_outputs.contains(&output)
                || self.pickers.iter().any(|p| p.output == output)
            {
                continue;
            }
            let Ok(region) = Region::new(&self.compositor) else {
                return;
            };
            for r in layout.input_rects() {
                region.add(r.x, r.y, r.width, r.height);
            }
            let scale = self
                .output_state
                .info(&output)
                .map_or(1, |i| i.scale_factor.max(1));
            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("linux-desktop-mcp-picker"),
                Some(&output),
            );
            layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
            layer.set_size(layout.width, layout.height);
            layer.set_margin(PROMPT_TOP_MARGIN, BADGE_MARGIN, 0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_input_region(Some(region.wl_region()));
            layer.commit();
            self.pickers.push(PromptSurf {
                output,
                layer,
                size: None,
                scale,
                top_margin: PROMPT_TOP_MARGIN,
            });
        }
    }

    fn draw_picker(&mut self, idx: usize) {
        let Some((entries, layout)) = self.active_picker.clone() else {
            return;
        };
        let p = &self.pickers[idx];
        let Some((w, h)) = p.size else { return };
        if w != layout.width || h != layout.height {
            return;
        }
        let scale = if p.scale > 1 && p.layer.set_buffer_scale(p.scale as u32).is_ok() {
            p.scale as u32
        } else {
            1
        };
        let (bw, bh) = (w * scale, h * scale);
        let (Ok(bw_i), Ok(bh_i)) = (i32::try_from(bw), i32::try_from(bh)) else {
            return;
        };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(bw_i, bh_i, bw_i * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let hovered = self
            .picker_hovered
            .as_ref()
            .and_then(|(s, btn)| (s == self.pickers[idx].layer.wl_surface()).then_some(*btn));
        let cands: Vec<HandoverCandidate> = entries.iter().map(|e| e.candidate.clone()).collect();
        self.renderer
            .render_picker(canvas, &layout, scale, &cands, hovered);
        let p = &self.pickers[idx];
        let wl = p.layer.wl_surface();
        wl.damage_buffer(0, 0, bw_i, bh_i);
        if buffer.attach_to(wl).is_ok() {
            p.layer.commit();
        }
    }

    fn handle_picker_click(&mut self, button: PickerButton) {
        let Some((entries, _)) = self.active_picker.clone() else {
            return;
        };
        self.clear_pickers();
        let mut all_pids: Vec<u32> = entries.iter().map(|e| e.candidate.daemon_pid).collect();
        all_pids.sort_unstable();
        all_pids.dedup();
        let mut selected_pid = None;
        if let PickerButton::Select(idx) = button
            && let Some(entry) = entries.get(idx)
        {
            selected_pid = Some(entry.candidate.daemon_pid);
            if let Err(err) = crate::mcp::screen_request::send_offer_handover(
                &self.dir,
                entry.candidate.daemon_pid,
                entry.candidate.session_id,
                &entry.candidate.window_id,
                Some(&entry.token),
            ) {
                eprintln!("linux-desktop-mcp overlay: failed offering handover: {err:#}");
            }
        }
        // Close any unused picker offers on other daemons (or all daemons on Cancel).
        for pid in all_pids {
            if selected_pid != Some(pid) {
                let _ = crate::mcp::screen_request::send_close_picker(&self.dir, pid);
            }
        }
    }

    fn redraw_all(&mut self, now: Instant) {
        for i in 0..self.surfaces.len() {
            self.draw(i, now);
        }
    }

    fn draw(&mut self, idx: usize, now: Instant) {
        let Some((rgb, progress, emerging)) = self.anim.render_params(now) else {
            return;
        };
        let (edge, w, h, requested_scale, can_scale, prev_drawn) = {
            let s = &self.surfaces[idx];
            let Some((w, h)) = s.size else { return };
            (
                s.edge,
                w,
                h,
                s.scale.max(1) as u32,
                s.layer.wl_surface().version() >= 3,
                s.drawn,
            )
        };

        let predicted_scale = if requested_scale > 1 && can_scale {
            requested_scale
        } else {
            1
        };
        let Some(pred_bw) = w.checked_mul(predicted_scale) else {
            return;
        };
        let Some(pred_bh) = h.checked_mul(predicted_scale) else {
            return;
        };
        let max_pred_px = match edge {
            Edge::Top | Edge::Bottom => pred_bh,
            Edge::Left | Edge::Right => pred_bw,
        };
        let pred_vis = visible_pixels(progress, max_pred_px, emerging);
        if prev_drawn == Some((rgb, pred_vis, (w, h), predicted_scale)) {
            return;
        }

        let effective_scale = if requested_scale > 1 {
            if self.surfaces[idx]
                .layer
                .set_buffer_scale(requested_scale)
                .is_ok()
            {
                requested_scale
            } else {
                1
            }
        } else {
            let _ = self.surfaces[idx].layer.set_buffer_scale(1);
            1
        };

        let Some(bw) = w.checked_mul(effective_scale) else {
            return;
        };
        let Some(bh) = h.checked_mul(effective_scale) else {
            return;
        };
        let (Ok(bw_i32), Ok(bh_i32)) = (i32::try_from(bw), i32::try_from(bh)) else {
            return;
        };
        let Some(stride) = bw_i32.checked_mul(4) else {
            return;
        };
        if bw_i32 == 0 || bh_i32 == 0 {
            return;
        }

        let max_edge_px = match edge {
            Edge::Top | Edge::Bottom => bh,
            Edge::Left | Edge::Right => bw,
        };
        let vis_px = visible_pixels(progress, max_edge_px, emerging);
        let draw_key = (rgb, vis_px, (w, h), effective_scale);
        if prev_drawn == Some(draw_key) {
            return;
        }

        let (buffer, canvas) =
            match self
                .pool
                .create_buffer(bw_i32, bh_i32, stride, wl_shm::Format::Argb8888)
            {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("linux-desktop-mcp overlay: buffer alloc failed: {err}");
                    return;
                }
            };
        paint_edge(canvas, edge, bw, bh, vis_px, rgb);
        let s = &mut self.surfaces[idx];
        let wl = s.layer.wl_surface();
        wl.damage_buffer(0, 0, bw_i32, bh_i32);
        if buffer.attach_to(wl).is_ok() {
            s.layer.commit();
            s.drawn = Some(draw_key);
        }
    }
}

impl SeatHandler for Overlay {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer(qh, &seat)
        {
            self.pointer = Some(ptr);
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer
            && let Some(ptr) = self.pointer.take()
        {
            ptr.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for Overlay {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let now = Instant::now();
        for ev in events {
            // 1. WP1 screen-request prompt surfaces (strictly separate from companion canvas).
            if let Some(p_idx) = self
                .prompts
                .iter()
                .position(|p| p.layer.wl_surface() == &ev.surface)
            {
                let Some((_, layout)) = self.active_prompt.clone() else {
                    continue;
                };
                let hit = layout.hit_test(ev.position.0, ev.position.1);
                match ev.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        let next = hit.map(|b| (ev.surface.clone(), b));
                        if self.hovered_btn != next {
                            self.hovered_btn = next;
                            self.draw_prompt(p_idx, now);
                        }
                    }
                    PointerEventKind::Leave { .. } => {
                        if self.hovered_btn.is_some() {
                            self.hovered_btn = None;
                            self.pressed_btn = None;
                            self.draw_prompt(p_idx, now);
                        }
                    }
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        self.pressed_btn = hit.map(|b| (ev.surface.clone(), b));
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        let pressed = self.pressed_btn.take();
                        if let (Some((ps, pbtn)), Some(rbtn)) = (pressed, hit)
                            && ps == ev.surface
                            && pbtn == rbtn
                        {
                            self.handle_prompt_click(rbtn);
                            return;
                        }
                    }
                    _ => {}
                }
                continue;
            }

            // 1b. Handover badge Take back button.
            if let Some(b_idx) = self
                .badges
                .iter()
                .position(|b| b.layer.wl_surface() == &ev.surface)
                && let Some(ref hl) = self.handover_badge_layout
            {
                let hit = hl.takeback_rect.contains(ev.position.0, ev.position.1);
                match ev.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        let next = hit.then(|| ev.surface.clone());
                        if self.badge_hovered != next {
                            self.badge_hovered = next;
                            self.draw_badge(b_idx);
                        }
                    }
                    PointerEventKind::Leave { .. } => {
                        if self.badge_hovered.is_some() {
                            self.badge_hovered = None;
                            self.badge_pressed = None;
                            self.draw_badge(b_idx);
                        }
                    }
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        self.badge_pressed = hit.then(|| ev.surface.clone());
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        let pressed = self.badge_pressed.take();
                        if hit && pressed.as_ref() == Some(&ev.surface) {
                            self.handle_takeback_click();
                            return;
                        }
                    }
                    _ => {}
                }
                continue;
            }

            // 1c. Handover session-picker card (`linux-desktop-mcp handover`).
            if let Some(pk_idx) = self
                .pickers
                .iter()
                .position(|p| p.layer.wl_surface() == &ev.surface)
            {
                let Some((_, layout)) = self.active_picker.clone() else {
                    continue;
                };
                let hit = layout.hit_test(ev.position.0, ev.position.1);
                match ev.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        let next = hit.map(|b| (ev.surface.clone(), b));
                        if self.picker_hovered != next {
                            self.picker_hovered = next;
                            self.draw_picker(pk_idx);
                        }
                    }
                    PointerEventKind::Leave { .. } => {
                        if self.picker_hovered.is_some() {
                            self.picker_hovered = None;
                            self.picker_pressed = None;
                            self.draw_picker(pk_idx);
                        }
                    }
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        self.picker_pressed = hit.map(|b| (ev.surface.clone(), b));
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        let pressed = self.picker_pressed.take();
                        if let (Some((ps, pbtn)), Some(rbtn)) = (pressed, hit)
                            && ps == ev.surface
                            && pbtn == rbtn
                        {
                            self.handle_picker_click(rbtn);
                            return;
                        }
                    }
                    _ => {}
                }
                continue;
            }

            // 2. WP5 companion-canvas surfaces (events go ONLY over overlay.sock).
            if let Some(c_idx) = self
                .canvas_surfaces
                .iter()
                .position(|c| c.layer.wl_surface() == &ev.surface)
            {
                let key = self.canvas_surfaces[c_idx].key.clone();
                let Some(layout) = self
                    .canvas_items
                    .iter()
                    .find(|e| e.key == key)
                    .map(|e| e.layout.clone())
                else {
                    continue;
                };
                let hit = layout.hit_test(ev.position.0, ev.position.1);
                match ev.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        let next = hit.map(|b| (ev.surface.clone(), b));
                        if self.canvas_hovered != next {
                            self.canvas_hovered = next;
                            self.draw_canvas_surface(c_idx);
                        }
                    }
                    PointerEventKind::Leave { .. } => {
                        if self.canvas_hovered.is_some() {
                            self.canvas_hovered = None;
                            self.canvas_pressed = None;
                            self.draw_canvas_surface(c_idx);
                        }
                    }
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        self.canvas_pressed = hit.map(|b| (ev.surface.clone(), b));
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        let pressed = self.canvas_pressed.take();
                        if let (Some((ps, pbtn)), Some(rbtn)) = (pressed, hit)
                            && ps == ev.surface
                            && pbtn == rbtn
                        {
                            self.handle_canvas_click(key, rbtn);
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

impl CompositorHandler for Overlay {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let scale = new_factor.max(1);
        let now = Instant::now();
        if let Some(idx) = self
            .surfaces
            .iter()
            .position(|s| s.layer.wl_surface() == surface)
            && self.surfaces[idx].scale != scale
        {
            self.surfaces[idx].scale = scale;
            self.surfaces[idx].drawn = None;
            self.draw(idx, now);
        }
        if let Some(idx) = self
            .badges
            .iter()
            .position(|b| b.layer.wl_surface() == surface)
            && self.badges[idx].scale != scale
        {
            self.badges[idx].scale = scale;
            self.draw_badge(idx);
        }
        if let Some(idx) = self
            .prompts
            .iter()
            .position(|p| p.layer.wl_surface() == surface)
            && self.prompts[idx].scale != scale
        {
            self.prompts[idx].scale = scale;
            self.draw_prompt(idx, now);
        }
        if let Some(idx) = self
            .pickers
            .iter()
            .position(|p| p.layer.wl_surface() == surface)
            && self.pickers[idx].scale != scale
        {
            self.pickers[idx].scale = scale;
            self.draw_picker(idx);
        }
        if let Some(idx) = self
            .canvas_surfaces
            .iter()
            .position(|c| c.layer.wl_surface() == surface)
            && self.canvas_surfaces[idx].scale != scale
        {
            self.canvas_surfaces[idx].scale = scale;
            self.draw_canvas_surface(idx);
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Overlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.closed_outputs.remove(&output);
        if self.anim.is_active() {
            self.ensure_output_surfaces(&output, qh);
        }
        if let Some(spec) = self.badge_spec.clone() {
            self.update_badge(Some(spec), qh);
        }
        if let Some((prompt, _)) = self.active_prompt.as_ref().cloned() {
            self.update_prompt(Some(prompt), qh);
        }
        if let Some((cands, _)) = self.active_picker.as_ref().cloned() {
            self.update_picker(Some(cands), qh);
        }
        if !self.canvas_items.is_empty() {
            self.sync_canvas_surfaces(qh);
        }
    }

    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let scale = self
            .output_state
            .info(&output)
            .map_or(1, |i| i.scale_factor.max(1));
        let now = Instant::now();
        for i in 0..self.surfaces.len() {
            if self.surfaces[i].output == output && self.surfaces[i].scale != scale {
                self.surfaces[i].scale = scale;
                self.surfaces[i].drawn = None;
                self.draw(i, now);
            }
        }
        for i in 0..self.badges.len() {
            if self.badges[i].output == output && self.badges[i].scale != scale {
                self.badges[i].scale = scale;
                self.draw_badge(i);
            }
        }
        for i in 0..self.prompts.len() {
            if self.prompts[i].output == output && self.prompts[i].scale != scale {
                self.prompts[i].scale = scale;
                self.draw_prompt(i, now);
            }
        }
        for i in 0..self.pickers.len() {
            if self.pickers[i].output == output && self.pickers[i].scale != scale {
                self.pickers[i].scale = scale;
                self.draw_picker(i);
            }
        }
        for i in 0..self.canvas_surfaces.len() {
            if self.canvas_surfaces[i].output == output && self.canvas_surfaces[i].scale != scale {
                self.canvas_surfaces[i].scale = scale;
                self.draw_canvas_surface(i);
            }
        }
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surfaces.retain(|s| s.output != output);
        self.badges.retain(|b| b.output != output);
        self.prompts.retain(|p| p.output != output);
        self.pickers.retain(|p| p.output != output);
        self.canvas_surfaces.retain(|c| c.output != output);
        self.closed_outputs.remove(&output);
    }
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.badges
            .retain(|b| b.layer.wl_surface() != layer.wl_surface());
        self.prompts
            .retain(|p| p.layer.wl_surface() != layer.wl_surface());
        self.pickers
            .retain(|p| p.layer.wl_surface() != layer.wl_surface());
        self.canvas_surfaces
            .retain(|c| c.layer.wl_surface() != layer.wl_surface());
        if let Some(pos) = self
            .surfaces
            .iter()
            .position(|s| s.layer.wl_surface() == layer.wl_surface())
        {
            let output = self.surfaces[pos].output.clone();
            self.closed_outputs.insert(output.clone());
            self.surfaces.retain(|s| s.output != output);
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(ci) = self
            .canvas_surfaces
            .iter()
            .position(|c| c.layer.wl_surface() == layer.wl_surface())
        {
            let (w, h) = configure.new_size;
            if w > 0 && h > 0 {
                self.canvas_surfaces[ci].size = Some((w, h));
                self.draw_canvas_surface(ci);
            }
            return;
        }
        if let Some(pi) = self
            .prompts
            .iter()
            .position(|p| p.layer.wl_surface() == layer.wl_surface())
        {
            let (w, h) = configure.new_size;
            if w > 0 && h > 0 {
                self.prompts[pi].size = Some((w, h));
                self.draw_prompt(pi, Instant::now());
            }
            return;
        }
        if let Some(pki) = self
            .pickers
            .iter()
            .position(|p| p.layer.wl_surface() == layer.wl_surface())
        {
            let (w, h) = configure.new_size;
            if w > 0 && h > 0 {
                self.pickers[pki].size = Some((w, h));
                self.draw_picker(pki);
            }
            return;
        }
        if let Some(bi) = self
            .badges
            .iter()
            .position(|b| b.layer.wl_surface() == layer.wl_surface())
        {
            let (w, h) = configure.new_size;
            if w > 0 && h > 0 {
                self.badges[bi].size = Some((w, h));
                self.draw_badge(bi);
            }
            return;
        }
        let Some(idx) = self
            .surfaces
            .iter()
            .position(|s| s.layer.wl_surface() == layer.wl_surface())
        else {
            return;
        };
        let (w, h) = configure.new_size;
        if w == 0 || h == 0 {
            return;
        }
        let now = Instant::now();
        self.surfaces[idx].size = Some((w, h));
        self.surfaces[idx].drawn = None;
        self.anim.on_first_configure(now);
        self.draw(idx, now);
    }
}

impl ShmHandler for Overlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Overlay {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(Overlay);
smithay_client_toolkit::delegate_dispatch2!(Overlay);

#[cfg(test)]
mod tests {
    use super::*;

    fn agg(state: State, stopped: bool) -> Aggregate {
        Aggregate {
            state,
            target: String::new(),
            client: String::new(),
            stopped,
            live: 1,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: Vec::new(),
            pending_pickers: Vec::new(),
            status: None,
            own_screen: false,
        }
    }

    fn px_at(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn requests_are_shown_except_after_a_stop_or_during_a_step_lease() {
        let mut a = agg(State::Asking, false);
        assert!(prompt_to_show(&a).is_none());
        a.pending_prompt = Some(PendingPrompt {
            request_id: "r1".into(),
            reason: "test".into(),
            window_label: "app".into(),
            steps: vec![],
            created_ms: 0,
            deadline_ms: None,
            daemon_pid: 1,
            kind: PromptKind::Steps,
            estimate_s: None,
            offer_handover: false,
        });
        assert!(prompt_to_show(&a).is_some());
        for (handover, shown) in [(false, false), (true, true)] {
            a.active_lease = Some(ActiveLease {
                request_id: "r0".into(),
                window_label: "app".into(),
                ends_at_ms: 0,
                handover,
                daemon_pid: 1,
                estimate_updated_ms: None,
                hard_ends_at_ms: None,
                awaiting_estimate: false,
            });
            assert_eq!(prompt_to_show(&a).is_some(), shown);
        }
        a.active_lease = None;
        a.stopped = true;
        assert!(prompt_to_show(&a).is_none());
    }

    #[test]
    fn colors_follow_state_with_stop_priority() {
        assert_eq!(color_for(&agg(State::Idle, false), 1000), None);
        assert_eq!(
            color_for(&agg(State::Observing, false), 1000),
            Some([0x3B, 0x82, 0xF6])
        );
        assert_eq!(
            color_for(&agg(State::Controlling, false), 1000),
            Some([0xF9, 0x73, 0x16])
        );
        assert_eq!(
            color_for(&agg(State::Asking, false), 1000),
            Some([0xF5, 0x9E, 0x0B])
        );
        assert_eq!(
            color_for(&agg(State::Lease, false), 1000),
            Some([0xF9, 0x73, 0x16])
        );
        assert_eq!(
            color_for(&agg(State::Idle, true), 1000),
            Some([0xEF, 0x44, 0x44])
        );
        assert_eq!(
            color_for(&agg(State::Controlling, true), 1000),
            Some([0xEF, 0x44, 0x44])
        );
        assert_eq!(
            color_for(&agg(State::Asking, true), 1000),
            Some([0xEF, 0x44, 0x44])
        );
    }

    fn with_status(state: State, last_ms: u64, status: crate::activity::AgentStatus) -> Aggregate {
        Aggregate {
            status: Some(LiveStatus {
                pid: 42,
                last_activity_ms: last_ms,
                status,
            }),
            ..agg(state, false)
        }
    }

    #[test]
    fn a_task_stays_visible_between_calls_until_done_or_long_silence() {
        let st = crate::activity::AgentStatus {
            note: "Cropping the photo".into(),
            action: "Clicking".into(),
            ..Default::default()
        };
        // Thinking on the user's screen: blue border and a badge with the agent's words.
        let a = with_status(State::Idle, 1_000, st.clone());
        assert_eq!(color_for(&a, 11_000), Some(OBSERVING_RGB));
        let b = badge_spec_for(&a, 11_000).unwrap();
        assert_eq!(b.text, "Agent thinking · Cropping the photo");
        assert_eq!(b.handover_daemon_pid, None);
        // A long silence is said out loud, and in the end the status goes away.
        let b = badge_spec_for(&a, 1_000 + 62_000).unwrap();
        assert!(b.text.contains("quiet for ~1 min"), "{}", b.text);
        assert!(badge_spec_for(&a, 1_000 + THINKING_MAX_MS).is_none());
        assert_eq!(color_for(&a, 1_000 + THINKING_MAX_MS), None);
        // An agent that only looked lets go of the screen much sooner.
        let looked = with_status(
            State::Idle,
            1_000,
            crate::activity::AgentStatus {
                looked_only: true,
                ..st.clone()
            },
        );
        assert_eq!(
            color_for(&looked, 1_000 + LOOKED_MAX_MS - 1),
            Some(OBSERVING_RGB)
        );
        assert_eq!(color_for(&looked, 1_000 + LOOKED_MAX_MS), None);
        assert!(badge_spec_for(&looked, 1_000 + LOOKED_MAX_MS).is_none());
        // A note from long ago no longer speaks for the current step.
        let old = with_status(State::Controlling, 900_000, st.clone());
        assert!(
            badge_spec_for(&old, 900_000)
                .unwrap()
                .text
                .ends_with("Clicking")
        );
        // Background work never draws a border.
        let bg = with_status(
            State::Idle,
            1_000,
            crate::activity::AgentStatus {
                background: true,
                ..st.clone()
            },
        );
        assert_eq!(color_for(&bg, 2_000), None);
        assert!(
            badge_spec_for(&bg, 2_000)
                .unwrap()
                .text
                .contains("background")
        );
        // Without a note the last action is shown; while controlling too.
        let c = with_status(
            State::Controlling,
            1_000,
            crate::activity::AgentStatus {
                note: String::new(),
                ..st.clone()
            },
        );
        assert_eq!(
            badge_spec_for(&c, 1_000).unwrap().text,
            "Agent using mouse and keyboard · Clicking"
        );
        // Finished: green badge, no border, gone after a while, one notification.
        let done = with_status(
            State::Idle,
            5_000,
            crate::activity::AgentStatus {
                note: "Saved <b>out.png</b>".into(),
                done: true,
                updated_ms: 5_000,
                ..Default::default()
            },
        );
        let b = badge_spec_for(&done, 6_000).unwrap();
        assert_eq!(b.rgb, DONE_BADGE_RGB);
        assert!(b.text.starts_with("Agent finished · Saved"));
        assert_eq!(color_for(&done, 6_000), None);
        assert!(badge_spec_for(&done, 5_000 + DONE_SHOW_MS).is_none());
        let mut n = DoneNotifier::default();
        assert!(!n.update(&done, 6_000).unwrap().contains('<'));
        assert_eq!(n.update(&done, 7_000), None);
        // The server exits right after: still shown, until a newer task or its time is up.
        let mut last = None;
        keep_finished(&mut last, &mut done.clone());
        let mut gone = agg(State::Idle, false);
        keep_finished(&mut last, &mut gone);
        assert!(badge_spec_for(&gone, 6_000).is_some());
        assert!(badge_spec_for(&gone, 5_000 + DONE_SHOW_MS).is_none());
        keep_finished(&mut last, &mut a.clone());
        assert!(last.is_none());
        // STOP hides all of it.
        let stopped = Aggregate {
            stopped: true,
            ..done
        };
        assert!(badge_spec_for(&stopped, 6_000).is_none());
    }

    #[test]
    fn badge_spec_covers_background_asking_and_lease_countdown() {
        let bg = badge_spec_for(&agg(State::Background, false), 1000).unwrap();
        assert_eq!(bg.text, BADGE_TEXT);
        assert_eq!(bg.rgb, BADGE_RGB);

        let ask = badge_spec_for(&agg(State::Asking, false), 1000).unwrap();
        assert_eq!(ask.text, ASKING_BADGE_TEXT);
        assert_eq!(ask.rgb, ASKING_BADGE_RGB);

        let mut lease_agg = agg(State::Lease, false);
        lease_agg.active_lease = Some(crate::activity::ActiveLease {
            request_id: "r1".into(),
            window_label: "gtk4_app".into(),
            ends_at_ms: 4200,
            handover: false,
            daemon_pid: 42,
            estimate_updated_ms: None,
            hard_ends_at_ms: None,
            awaiting_estimate: false,
        });
        let lease = badge_spec_for(&lease_agg, 1500).unwrap();
        assert_eq!(lease.text, "Agent using your screen: 3 s");
        assert_eq!(lease.rgb, LEASE_BADGE_RGB);

        assert!(badge_spec_for(&agg(State::Asking, true), 1000).is_none());
        assert!(badge_spec_for(&agg(State::Controlling, false), 1000).is_none());
    }

    #[test]
    fn badge_shows_only_for_background_work_and_paints_text() {
        assert!(badge_for(&agg(State::Background, false)));
        assert!(!badge_for(&agg(State::Background, true)));
        assert!(!badge_for(&agg(State::Controlling, false)));
        assert!(!badge_for(&agg(State::Idle, false)));
        assert_eq!(color_for(&agg(State::Background, false), 1000), None);
        for c in BADGE_TEXT.chars().filter(|c| *c != ' ') {
            assert_ne!(glyph(c), [0; 7], "glyph for {c}");
        }
        let (w, h) = badge_size(BADGE_TEXT);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        paint_badge(&mut buf, w, h, 1, BADGE_TEXT);
        assert_eq!(px_at(&buf, w, 0, 0)[3], 0);
        assert_eq!(px_at(&buf, w, w / 2, 1)[3], 0xFF);
        let white = buf
            .chunks(4)
            .filter(|p| p == &[0xFF, 0xFF, 0xFF, 0xFF])
            .count();
        assert!(white > 200, "{white}");
    }

    /// `BADGE_PNG_DUMP=<path> cargo test dump_badge -- --ignored`: raw RGBA for a visual check.
    #[test]
    #[ignore]
    fn dump_badge() {
        let path = std::env::var("BADGE_PNG_DUMP").expect("BADGE_PNG_DUMP");
        let (w, h) = badge_size(BADGE_TEXT);
        let (w, h) = (w * 2, h * 2);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        paint_badge(&mut buf, w, h, 2, BADGE_TEXT);
        let rgba: Vec<u8> = buf
            .chunks(4)
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect();
        std::fs::write(
            &path,
            [&w.to_le_bytes()[..], &h.to_le_bytes(), &rgba].concat(),
        )
        .unwrap();
    }

    #[test]
    fn frame_has_opaque_edges_and_transparent_interior() {
        let (w, h) = (20u32, 12u32);
        let mut buf = vec![0xAA; (w * h * 4) as usize];
        paint_frame(&mut buf, w, h, 2, [0x10, 0x20, 0x30]);
        for (x, y) in [
            (0, 0),
            (w - 1, 0),
            (0, h - 1),
            (w - 1, h - 1),
            (10, 1),
            (1, 6),
        ] {
            assert_eq!(px_at(&buf, w, x, y), [0x30, 0x20, 0x10, 0xFF], "({x},{y})");
        }
        assert_eq!(px_at(&buf, w, 2, 2), [0, 0, 0, 0]);
        assert_eq!(px_at(&buf, w, 10, 6), [0, 0, 0, 0]);
    }

    #[test]
    fn paint_edge_emerges_inward_from_all_four_edges_without_corner_gaps() {
        let rgb = [0x10, 0x20, 0x30];
        let bgra = [0x30, 0x20, 0x10, 0xFF];
        let clear = [0, 0, 0, 0];

        let mut top = vec![0xAA; (20 * 6 * 4) as usize];
        paint_edge(&mut top, Edge::Top, 20, 6, 2, rgb);
        assert_eq!(px_at(&top, 20, 10, 0), bgra);
        assert_eq!(px_at(&top, 20, 10, 1), bgra);
        assert_eq!(px_at(&top, 20, 10, 2), clear);
        assert_eq!(px_at(&top, 20, 10, 5), clear);
        assert_eq!(px_at(&top, 20, 0, 5), bgra);
        assert_eq!(px_at(&top, 20, 1, 5), bgra);
        assert_eq!(px_at(&top, 20, 2, 5), clear);
        assert_eq!(px_at(&top, 20, 18, 5), bgra);
        assert_eq!(px_at(&top, 20, 19, 5), bgra);
        assert_eq!(px_at(&top, 20, 17, 5), clear);

        let mut bottom = vec![0xAA; (20 * 6 * 4) as usize];
        paint_edge(&mut bottom, Edge::Bottom, 20, 6, 2, rgb);
        assert_eq!(px_at(&bottom, 20, 10, 5), bgra);
        assert_eq!(px_at(&bottom, 20, 10, 4), bgra);
        assert_eq!(px_at(&bottom, 20, 10, 3), clear);
        assert_eq!(px_at(&bottom, 20, 10, 0), clear);
        assert_eq!(px_at(&bottom, 20, 0, 0), bgra);
        assert_eq!(px_at(&bottom, 20, 1, 0), bgra);
        assert_eq!(px_at(&bottom, 20, 2, 0), clear);
        assert_eq!(px_at(&bottom, 20, 19, 0), bgra);

        let mut left = vec![0xAA; (6 * 10 * 4) as usize];
        paint_edge(&mut left, Edge::Left, 6, 10, 2, rgb);
        assert_eq!(px_at(&left, 6, 0, 5), bgra);
        assert_eq!(px_at(&left, 6, 1, 5), bgra);
        assert_eq!(px_at(&left, 6, 2, 5), clear);
        assert_eq!(px_at(&left, 6, 5, 5), clear);

        let mut right = vec![0xAA; (6 * 10 * 4) as usize];
        paint_edge(&mut right, Edge::Right, 6, 10, 2, rgb);
        assert_eq!(px_at(&right, 6, 5, 5), bgra);
        assert_eq!(px_at(&right, 6, 4, 5), bgra);
        assert_eq!(px_at(&right, 6, 3, 5), clear);
        assert_eq!(px_at(&right, 6, 0, 5), clear);

        paint_edge(&mut left, Edge::Left, 6, 10, 0, rgb);
        assert!(left.iter().all(|&b| b == 0));

        paint_edge(&mut right, Edge::Right, 6, 10, 6, rgb);
        for y in 0..10 {
            for x in 0..6 {
                assert_eq!(px_at(&right, 6, x, y), bgra);
            }
        }
    }

    #[test]
    fn border_animation_emerge_steady_color_swap_and_retract() {
        let blue = [0x3B, 0x82, 0xF6];
        let orange = [0xF9, 0x73, 0x16];
        let t0 = Instant::now();

        let mut anim = BorderAnim::Idle;
        assert!(!anim.is_active());
        assert!(!anim.is_animating());

        anim.set_target(Some(blue), t0, false);
        assert!(anim.is_active());
        assert!(anim.is_animating());
        let (c, p, emerging) = anim.render_params(t0).unwrap();
        assert_eq!(c, blue);
        assert_eq!(visible_pixels(p, BORDER_PX, emerging), 1);

        let t_cfg = t0 + Duration::from_millis(5);
        anim.on_first_configure(t_cfg);

        let mut prev_vis = 0;
        for ms in [0, 16, 32, 48, 64, 80, 96, 110] {
            let t = t_cfg + Duration::from_millis(ms);
            let (_, p, em) = anim.render_params(t).unwrap();
            let vis = visible_pixels(p, BORDER_PX, em);
            assert!(vis >= prev_vis && vis <= BORDER_PX, "ms={ms} vis={vis}");
            prev_vis = vis;
        }
        assert_eq!(prev_vis, BORDER_PX);

        assert!(!anim.advance(t_cfg + EMERGE_DURATION));
        assert!(!anim.is_animating());
        assert!(anim.is_active());

        let t_swap = t_cfg + Duration::from_millis(200);
        anim.set_target(Some(orange), t_swap, true);
        assert!(!anim.is_animating());
        assert_eq!(anim.render_params(t_swap), Some((orange, 1.0, false)));

        let t_ret = t_swap + Duration::from_millis(50);
        anim.set_target(None, t_ret, true);
        assert!(anim.is_animating());
        let mut prev_vis = BORDER_PX;
        for ms in [0, 20, 40, 60, 80, 100] {
            let t = t_ret + Duration::from_millis(ms);
            let (_, p, em) = anim.render_params(t).unwrap();
            let vis = visible_pixels(p, BORDER_PX, em);
            assert!(vis <= prev_vis, "ms={ms} vis={vis} prev={prev_vis}");
            prev_vis = vis;
        }
        assert_eq!(prev_vis, 0);

        let mut rev = BorderAnim::Idle;
        rev.set_target(Some(blue), t0, true);
        rev.advance(t0 + EMERGE_DURATION);
        rev.set_target(None, t0 + Duration::from_millis(200), true);
        let t_mid = t0 + Duration::from_millis(230);
        let mid_p = rev.progress(t_mid);
        assert!(mid_p > 0.0 && mid_p < 1.0);
        rev.set_target(Some(orange), t_mid, true);
        assert!((rev.progress(t_mid) - mid_p).abs() < 1e-4);

        assert!(anim.advance(t_ret + RETRACT_DURATION));
        assert!(!anim.is_active());
        assert!(!anim.is_animating());
    }

    #[test]
    fn notify_tracker_tracks_all_states_and_debounces_idle() {
        let mut tr = NotifyTracker::new();
        let t0 = Instant::now();

        assert_eq!(tr.update(&agg(State::Idle, false), t0), None);
        assert_eq!(
            tr.update(&agg(State::Observing, false), t0),
            Some("Agent is observing the screen")
        );
        assert_eq!(tr.update(&agg(State::Observing, false), t0), None);
        assert_eq!(
            tr.update(&agg(State::Controlling, false), t0),
            Some("Agent is controlling the screen")
        );
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(tr.update(&agg(State::Idle, false), t1), None);
        assert_eq!(
            tr.update(&agg(State::Idle, false), t1 + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            tr.update(&agg(State::Controlling, false), t1 + Duration::from_secs(6)),
            None
        );
        let t2 = t1 + Duration::from_secs(7);
        assert_eq!(tr.update(&agg(State::Idle, false), t2), None);
        assert_eq!(
            tr.update(&agg(State::Idle, false), t2 + NOTIFY_IDLE_DEBOUNCE),
            Some("Agent released the screen")
        );
        assert_eq!(
            tr.update(&agg(State::Idle, true), t2 + Duration::from_secs(11)),
            Some("Agent input STOPPED (run `linux-desktop-mcp resume`)")
        );
    }

    #[test]
    fn lock_is_exclusive() {
        let dir = std::env::temp_dir().join(format!("ldm-overlay-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!overlay_running(&dir));
        let first = acquire_lock(&dir).unwrap();
        assert!(first.is_some());
        assert!(acquire_lock(&dir).unwrap().is_none());
        assert!(overlay_running(&dir));
        drop(first);
        assert!(!overlay_running(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn layer_surface_rect_follows_anchor_and_margins() {
        let out = (1920, 0, 1920, 1080); // second monitor
        // Bottom-right bubble, 24 px margins.
        assert_eq!(
            layer_surface_rect(
                out,
                Anchor::BOTTOM | Anchor::RIGHT,
                (0, 24, 24, 0),
                (300, 120)
            ),
            (1920 + 1920 - 24 - 300, 1080 - 24 - 120, 300, 120)
        );
        // Top-left placed card.
        assert_eq!(
            layer_surface_rect(
                out,
                Anchor::TOP | Anchor::LEFT,
                (200, 0, 0, 300),
                (400, 100)
            ),
            (1920 + 300, 200, 400, 100)
        );
        // No horizontal anchor: centred.
        assert_eq!(
            layer_surface_rect(out, Anchor::TOP, (52, 0, 0, 0), (600, 200)),
            (1920 + 660, 52, 600, 200)
        );
    }

    #[test]
    fn fade_scales_every_premultiplied_channel() {
        let mut px = [255u8, 200, 100, 0];
        fade_premultiplied(&mut px, HOVER_FADE);
        assert_eq!(px, [51, 40, 20, 0]);
    }

    #[test]
    fn prompt_card_hides_every_canvas_item_and_lock_hides_its_connection() {
        let keys: Vec<CanvasItemKey> = vec![
            (1, 10, "bubble".into()),
            (1, 10, "fake-steps".into()),
            (2, 11, "other".into()),
        ];
        let mut locked = HashMap::new();
        assert_eq!(
            visible_canvas_keys(keys.iter(), &locked, false),
            vec![0, 1, 2]
        );
        // A pending screen request's card: nothing of any session's canvas may cover it.
        assert!(visible_canvas_keys(keys.iter(), &locked, true).is_empty());
        locked.insert(1, true);
        assert_eq!(visible_canvas_keys(keys.iter(), &locked, false), vec![2]);
        assert!(visible_canvas_keys(keys.iter(), &locked, true).is_empty());
    }

    #[test]
    fn canvas_redraw_coalescer_throttles_to_60fps() {
        let t0 = Instant::now();
        let mut c = CanvasRedrawCoalescer::new(CANVAS_FRAME_INTERVAL);
        assert!(!c.take_due(t0));
        assert!(c.time_until_due(t0).is_none());

        // First mark draws immediately.
        c.mark_dirty();
        assert_eq!(c.time_until_due(t0), Some(Duration::ZERO));
        assert!(c.take_due(t0));
        assert!(!c.take_due(t0));

        // Burst of streaming updates within 16 ms coalesces into a single future draw.
        for ms in [2u64, 5, 10, 14] {
            c.mark_dirty();
            assert!(!c.take_due(t0 + Duration::from_millis(ms)));
            assert!(c.time_until_due(t0 + Duration::from_millis(ms)).is_some());
        }
        assert!(c.take_due(t0 + CANVAS_FRAME_INTERVAL));
        assert!(c.time_until_due(t0 + CANVAS_FRAME_INTERVAL).is_none());
    }

    #[test]
    fn handover_badge_text_covers_estimate_updated_passed_and_waiting() {
        let base = crate::activity::ActiveLease {
            request_id: "r1".into(),
            window_label: "firefox".into(),
            ends_at_ms: 200_000,
            handover: true,
            daemon_pid: 42,
            estimate_updated_ms: Some(10_000),
            hard_ends_at_ms: Some(215_000),
            awaiting_estimate: false,
        };
        // 170 s remaining (~3 min), updated 20 s ago.
        let txt = format_handover_badge_text(&base, None, 30_000);
        assert!(txt.contains("AGENT HAS THE SCREEN"), "{txt}");
        assert!(txt.contains("~3 min left"), "{txt}");
        assert!(txt.contains("updated 20 s ago"), "{txt}");

        // Estimate passed (inside 15 s grace).
        let passed = format_handover_badge_text(&base, None, 205_000);
        assert!(passed.contains("agent's estimate passed"), "{passed}");

        // Waiting for initial estimate on user-offered handover.
        let mut waiting = base.clone();
        waiting.awaiting_estimate = true;
        let wtxt = format_handover_badge_text(&waiting, None, 12_000);
        assert!(wtxt.contains("waiting for estimate"), "{wtxt}");

        // badge_spec_for sets handover_daemon_pid = Some(42) for handovers, None for step leases.
        let mut ho_agg = agg(State::Lease, false);
        ho_agg.active_lease = Some(base);
        let spec = badge_spec_for(&ho_agg, 30_000).unwrap();
        assert_eq!(spec.handover_daemon_pid, Some(42));
    }

    #[test]
    fn picker_offer_multi_daemon_aggregation_freshness_and_input_regions() {
        let c1 = crate::activity::HandoverCandidate {
            daemon_pid: 42,
            session_id: 1,
            client: "saathi".into(),
            window_id: "0x1".into(),
            window_label: "firefox — Docs".into(),
            last_action: "press Next".into(),
        };
        let c2 = crate::activity::HandoverCandidate {
            daemon_pid: 99,
            session_id: 2,
            client: "claude".into(),
            window_id: "0x2".into(),
            window_label: "code — main.rs".into(),
            last_action: String::new(),
        };
        let now = crate::activity::now_ms();
        let offer1 = crate::activity::PickerOffer {
            token: crate::activity::generate_picker_token(),
            created_ms: now,
            candidates: vec![c1.clone()],
        };
        let offer2 = crate::activity::PickerOffer {
            token: crate::activity::generate_picker_token(),
            created_ms: now + 10,
            candidates: vec![c2.clone()],
        };
        assert_eq!(offer1.token.len(), 32);
        assert_ne!(offer1.token, offer2.token);
        assert!(crate::activity::is_picker_offer_fresh(&offer1, now + 1_000));
        assert!(!crate::activity::is_picker_offer_fresh(
            &offer1,
            now + crate::activity::PICKER_OFFER_TTL_MS + 1
        ));
        assert!(!crate::activity::is_picker_offer_fresh(
            &offer1,
            now.saturating_sub(10_000)
        ));

        // Aggregate merges `pending_picker` across multiple live daemons.
        let sf1 = crate::activity::StateFile {
            pid: 42,
            state: State::Idle,
            since_ms: 1,
            last_activity_ms: now,
            target: String::new(),
            client: String::new(),
            read_only: false,
            start_time_ticks: 0,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: vec![c1.clone()],
            pending_picker: Some(offer1.clone()),
            status: None,
            own_screen: false,
        };
        let sf2 = crate::activity::StateFile {
            pid: 99,
            state: State::Idle,
            since_ms: 1,
            last_activity_ms: now,
            target: String::new(),
            client: String::new(),
            read_only: false,
            start_time_ticks: 0,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: vec![c2.clone()],
            pending_picker: Some(offer2.clone()),
            status: None,
            own_screen: false,
        };
        let combined = crate::activity::aggregate_files(&[sf1, sf2], false, |_| true);
        assert_eq!(combined.pending_pickers.len(), 2);
        assert_eq!(combined.pending_pickers[0], offer1);
        assert_eq!(combined.pending_pickers[1], offer2);

        // Picker input region covers ONLY candidate rows + Cancel button (rest is click-through).
        let cands = vec![c1, c2];
        let mut renderer = CanvasRenderer::new();
        let layout = renderer.layout_picker(&cands);
        let rects = layout.input_rects();
        assert_eq!(rects.len(), cands.len() + 1);
        for r in &rects {
            assert!(r.x >= 0 && r.y >= 0);
            assert!(r.x + r.width <= layout.width as i32);
            assert!(r.y + r.height <= layout.height as i32);
        }
        // Top-left header area of the picker card is click-through (not inside any input rect).
        assert!(layout.hit_test(4.0, 4.0).is_none());
        // Handover badge input region covers ONLY the Take back button (left text is click-through).
        let badge = renderer.layout_handover_badge("AGENT HAS THE SCREEN — ~2 min left");
        assert!(!badge.takeback_rect.contains(4.0, 4.0));
        assert!(badge.takeback_rect.x > 0);
        assert!(badge.takeback_rect.contains(
            f64::from(badge.takeback_rect.x + 4),
            f64::from(badge.takeback_rect.y + 4)
        ));
    }
}
