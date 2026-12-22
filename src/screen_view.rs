//! `linux-desktop-mcp screen view`: a view-only window on the user's desktop that shows an agent's
//! virtual screen. It sends no input there and opens no network port.

use std::os::fd::AsFd as _;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::RgbImage;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, QueueHandle};

use crate::backends::hyprland::decode_ppm_p6_to_rgb;
use crate::mcp::resize_rgb_bilinear;
use crate::screen::ScreenEnv;

/// Pause between two captures (about 5 frames per second with the capture itself).
const FRAME_PAUSE: Duration = Duration::from_millis(150);

/// Show `env`'s screen until the window is closed or the screen ends.
pub fn run(env: &ScreenEnv) -> Result<()> {
    let first = capture(env).context("capturing the virtual screen")?;
    let conn = Connection::connect_to_env()
        .context("`screen view` needs a Wayland desktop to open its window on")?;
    let (globals, mut queue) = registry_queue_init::<View>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let xdg = XdgShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let window = xdg.create_window(
        compositor.create_surface(&qh),
        WindowDecorations::RequestServer,
        &qh,
    );
    window.set_title(format!("Agent's screen (view only, pid {})", env.pid));
    window.set_app_id("linux-desktop-mcp-screen");
    window.set_min_size(Some((320, 200)));
    window.commit();

    let mut view = View {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        pool: SlotPool::new((env.width * env.height * 4) as usize, &shm)?,
        shm,
        window,
        size: (env.width, env.height),
        frame: first,
        configured: false,
        dirty: true,
        exit: false,
    };
    let (tx, rx) = channel();
    let (stop_tx, stop_rx) = channel::<()>();
    let source = env.clone();
    std::thread::spawn(move || capture_loop(&source, &tx, &stop_rx));

    while !view.exit {
        queue.dispatch_pending(&mut view)?;
        loop {
            use std::sync::mpsc::TryRecvError;
            match rx.try_recv() {
                Ok(img) => {
                    view.frame = img;
                    view.dirty = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    println!("The virtual screen has ended.");
                    return Ok(());
                }
            }
        }
        view.draw()?;
        not_ready_is_fine(conn.flush())?;
        if let Some(guard) = queue.prepare_read() {
            let ready = {
                let fd = conn.as_fd();
                let mut fds = [PollFd::new(&fd, PollFlags::IN)];
                let wait = Timespec {
                    tv_sec: 0,
                    tv_nsec: 50_000_000,
                };
                matches!(poll(&mut fds, Some(&wait)), Ok(n) if n > 0)
            };
            if ready {
                not_ready_is_fine(guard.read().map(|_| ()))?;
            }
        }
    }
    drop(stop_tx);
    Ok(())
}

/// The desktop's socket is non-blocking: being full or empty for a moment is not an error.
fn not_ready_is_fine(r: Result<(), WaylandError>) -> Result<()> {
    match r {
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        r => Ok(r?),
    }
}

fn capture(env: &ScreenEnv) -> Result<RgbImage> {
    let mut cmd = Command::new("grim");
    env.apply(&mut cmd);
    let out = cmd
        .args(["-c", "-t", "ppm", "-"])
        .stderr(Stdio::null())
        .output()
        .context("running `grim` (is it installed?)")?;
    if !out.status.success() {
        bail!("`grim` failed ({})", out.status);
    }
    decode_ppm_p6_to_rgb(out.stdout)
}

/// Send every changed frame until the screen is gone or the window closes.
fn capture_loop(env: &ScreenEnv, tx: &Sender<RgbImage>, stop: &Receiver<()>) {
    let mut last: Option<RgbImage> = None;
    let mut failed = 0;
    loop {
        match capture(env) {
            Ok(img) => {
                failed = 0;
                if last.as_ref() != Some(&img) {
                    if tx.send(img.clone()).is_err() {
                        return;
                    }
                    last = Some(img);
                }
            }
            Err(_) => {
                failed += 1;
                if failed >= 3 {
                    return;
                }
            }
        }
        if !matches!(
            stop.recv_timeout(FRAME_PAUSE),
            Err(RecvTimeoutError::Timeout)
        ) {
            return;
        }
    }
}

struct View {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    window: Window,
    size: (u32, u32),
    frame: RgbImage,
    configured: bool,
    dirty: bool,
    exit: bool,
}

/// Where a `src`-sized picture goes in a `dst`-sized window: scaled to fit, centred.
fn fit(src: (u32, u32), dst: (u32, u32)) -> (u32, u32, u32, u32) {
    let scale = (f64::from(dst.0) / f64::from(src.0.max(1)))
        .min(f64::from(dst.1) / f64::from(src.1.max(1)));
    let w = ((f64::from(src.0) * scale).round() as u32).clamp(1, dst.0);
    let h = ((f64::from(src.1) * scale).round() as u32).clamp(1, dst.1);
    ((dst.0 - w) / 2, (dst.1 - h) / 2, w, h)
}

impl View {
    fn draw(&mut self) -> Result<()> {
        if !self.configured || !self.dirty {
            return Ok(());
        }
        let (w, h) = self.size;
        let (x0, y0, iw, ih) = fit(self.frame.dimensions(), self.size);
        let scaled;
        let img = if (iw, ih) == self.frame.dimensions() {
            &self.frame
        } else {
            scaled = resize_rgb_bilinear(&self.frame, iw, ih);
            &scaled
        };
        let (buffer, canvas) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Xrgb8888)?;
        canvas.fill(0);
        for (row, line) in img.as_raw().chunks_exact(iw as usize * 3).enumerate() {
            let start = ((row + y0 as usize) * w as usize + x0 as usize) * 4;
            let out = &mut canvas[start..start + iw as usize * 4];
            for (px, rgb) in out
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(line.as_chunks::<3>().0)
            {
                *px = [rgb[2], rgb[1], rgb[0], 0xFF];
            }
        }
        let surface = self.window.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        buffer.attach_to(surface)?;
        self.window.commit();
        self.dirty = false;
        Ok(())
    }
}

impl WindowHandler for View {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if let Some(w) = configure.new_size.0 {
            self.size.0 = w.get();
        }
        if let Some(h) = configure.new_size.1 {
            self.size.1 = h.get();
        }
        self.configured = true;
        self.dirty = true;
    }
}

impl CompositorHandler for View {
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

impl OutputHandler for View {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for View {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for View {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_registry!(View);
smithay_client_toolkit::delegate_dispatch2!(View);

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn picture_is_scaled_to_fit_and_centred() {
        assert_eq!(fit((1280, 800), (1280, 800)), (0, 0, 1280, 800));
        assert_eq!(fit((1280, 800), (640, 800)), (0, 200, 640, 400));
        assert_eq!(fit((1280, 800), (2560, 800)), (640, 0, 1280, 800));
    }
}
