//! Screen-border overlay (`linux-desktop-mcp overlay`).
//!
//! Draws a click-through frame on every output via wlr-layer-shell while an agent is observing
//! (blue), controlling (orange) or while the panic stop is engaged (red). Falls back to
//! `notify-send` notifications where layer-shell is unavailable (GNOME, X11).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags};
use rustix::fs::{FlockOperation, flock};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, QueueHandle};

use crate::activity::{self, Aggregate, State};

/// Frame thickness in logical pixels.
const BORDER_PX: u32 = 5;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Exit after this long without any live server state file.
const NO_SERVER_EXIT: Duration = Duration::from_secs(60);

/// Opaque RGB colour for the aggregate state (`None` = draw nothing).
pub fn color_for(agg: &Aggregate) -> Option<[u8; 3]> {
    if agg.stopped {
        return Some([0xEF, 0x44, 0x44]);
    }
    match agg.state {
        State::Idle => None,
        State::Observing => Some([0x3B, 0x82, 0xF6]),
        State::Controlling => Some([0xF9, 0x73, 0x16]),
    }
}

/// Fill an ARGB8888 (little-endian: B, G, R, A) buffer with a `thickness`-pixel frame and a fully
/// transparent interior.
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
pub fn acquire_lock(dir: &Path) -> Result<Option<File>> {
    activity::ensure_dir(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("overlay.lock"))
        .context("Failed to open overlay.lock")?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(e).context("flock overlay.lock"),
    }
}

/// Whether an overlay process currently holds the lock (used by `doctor`).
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
        Err(_) => true,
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
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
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

fn notify(msg: &str) {
    match Command::new("notify-send")
        .args(["-a", "linux-desktop-mcp", msg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => eprintln!("linux-desktop-mcp overlay: notify-send failed: {err}"),
    }
}

/// Notification-only mode: one notification per idle<->controlling transition.
fn notify_loop(dir: PathBuf) -> Result<()> {
    let mut watch = Watch::new(dir);
    let mut controlling = false;
    while let Some(agg) = watch.poll() {
        let now = agg.state == State::Controlling;
        if now != controlling {
            notify(if now {
                "Agent is controlling the screen"
            } else {
                "Agent released the screen"
            });
            controlling = now;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Ok(())
}

struct Surf {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    size: Option<(u32, u32)>,
    scale: i32,
    drawn: Option<([u8; 3], (u32, u32), i32)>,
}

struct Overlay {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    surfaces: Vec<Surf>,
    color: Option<[u8; 3]>,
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
    let pool = SlotPool::new(4096, &shm).context("shm pool")?;

    let mut state = Overlay {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        layer_shell,
        shm,
        pool,
        surfaces: Vec::new(),
        color: None,
    };
    let mut watch = Watch::new(dir.to_path_buf());
    let mut last_prune = Instant::now();

    loop {
        queue.dispatch_pending(&mut state).context("dispatch")?;
        queue.flush().context("flush")?;
        if let Some(guard) = queue.prepare_read() {
            let ts = rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: POLL_INTERVAL.as_nanos() as _,
            };
            let readable = {
                let fd = guard.connection_fd();
                let mut fds = [PollFd::new(&fd, PollFlags::IN)];
                matches!(rustix::event::poll(&mut fds, Some(&ts)), Ok(n) if n > 0)
            };
            if readable {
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
        }
        queue.dispatch_pending(&mut state).context("dispatch")?;

        let Some(agg) = watch.poll() else {
            return Ok(());
        };
        if last_prune.elapsed() > Duration::from_secs(30) {
            activity::prune_dead(dir);
            last_prune = Instant::now();
        }
        state.set_color(color_for(&agg), &qh);
    }
}

impl Overlay {
    fn set_color(&mut self, color: Option<[u8; 3]>, qh: &QueueHandle<Self>) {
        self.color = color;
        match color {
            None => self.surfaces.clear(),
            Some(_) => {
                let outputs: Vec<_> = self.output_state.outputs().collect();
                for out in outputs {
                    self.ensure_surface(&out, qh);
                }
                for i in 0..self.surfaces.len() {
                    self.draw(i);
                }
            }
        }
    }

    fn ensure_surface(&mut self, output: &wl_output::WlOutput, qh: &QueueHandle<Self>) {
        if self.surfaces.iter().any(|s| &s.output == output) {
            return;
        }
        let scale = self
            .output_state
            .info(output)
            .map_or(1, |i| i.scale_factor.max(1));
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("linux-desktop-mcp-overlay"),
            Some(output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);
        // Empty input region: the overlay never receives (or blocks) pointer/touch input.
        match Region::new(&self.compositor) {
            Ok(region) => layer.set_input_region(Some(region.wl_region())),
            Err(err) => eprintln!("linux-desktop-mcp overlay: input region failed: {err}"),
        }
        layer.commit();
        self.surfaces.push(Surf {
            output: output.clone(),
            layer,
            size: None,
            scale,
            drawn: None,
        });
    }

    fn draw(&mut self, idx: usize) {
        let Some(rgb) = self.color else { return };
        let (w, h, scale) = {
            let s = &self.surfaces[idx];
            let Some((w, h)) = s.size else { return };
            if s.drawn == Some((rgb, (w, h), s.scale)) {
                return;
            }
            (w, h, s.scale)
        };
        let (bw, bh) = (w * scale as u32, h * scale as u32);
        let stride = bw as i32 * 4;
        let (buffer, canvas) =
            match self
                .pool
                .create_buffer(bw as i32, bh as i32, stride, wl_shm::Format::Argb8888)
            {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("linux-desktop-mcp overlay: buffer alloc failed: {err}");
                    return;
                }
            };
        paint_frame(canvas, bw, bh, BORDER_PX * scale as u32, rgb);
        let s = &mut self.surfaces[idx];
        let wl = s.layer.wl_surface();
        let _ = s.layer.set_buffer_scale(scale as u32);
        wl.damage_buffer(0, 0, bw as i32, bh as i32);
        if buffer.attach_to(wl).is_ok() {
            s.layer.commit();
            s.drawn = Some((rgb, (w, h), s.scale));
        }
    }
}

impl CompositorHandler for Overlay {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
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
        if self.color.is_some() {
            self.ensure_surface(&output, qh);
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
        for i in 0..self.surfaces.len() {
            if self.surfaces[i].output == output && self.surfaces[i].scale != scale {
                self.surfaces[i].scale = scale;
                self.draw(i);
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
    }
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.surfaces
            .retain(|s| s.layer.wl_surface() != layer.wl_surface());
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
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
        self.surfaces[idx].size = Some((w, h));
        self.surfaces[idx].drawn = None;
        self.draw(idx);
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
    registry_handlers![OutputState];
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
            stopped,
            live: 1,
        }
    }

    #[test]
    fn colors_follow_state_with_stop_priority() {
        assert_eq!(color_for(&agg(State::Idle, false)), None);
        assert_eq!(
            color_for(&agg(State::Observing, false)),
            Some([0x3B, 0x82, 0xF6])
        );
        assert_eq!(
            color_for(&agg(State::Controlling, false)),
            Some([0xF9, 0x73, 0x16])
        );
        assert_eq!(color_for(&agg(State::Idle, true)), Some([0xEF, 0x44, 0x44]));
        assert_eq!(
            color_for(&agg(State::Controlling, true)),
            Some([0xEF, 0x44, 0x44])
        );
    }

    #[test]
    fn frame_has_opaque_edges_and_transparent_interior() {
        let (w, h) = (20u32, 12u32);
        let mut buf = vec![0xAA; (w * h * 4) as usize];
        paint_frame(&mut buf, w, h, 2, [0x10, 0x20, 0x30]);
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        // BGRA byte order, opaque on all four corners and edges.
        for (x, y) in [
            (0, 0),
            (w - 1, 0),
            (0, h - 1),
            (w - 1, h - 1),
            (10, 1),
            (1, 6),
        ] {
            assert_eq!(at(x, y), [0x30, 0x20, 0x10, 0xFF], "({x},{y})");
        }
        assert_eq!(at(2, 2), [0, 0, 0, 0]);
        assert_eq!(at(10, 6), [0, 0, 0, 0]);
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
}
