//! The isolated virtual screen (`serve --virtual-screen`): a headless sway with its own runtime
//! directory, D-Bus session and accessibility bus, so an agent works next to the user instead of
//! on their desktop.
//!
//! Only calls that belong to the screen get its environment ([`ScreenEnv`]); the overlay,
//! notifications, lock check and panic stop stay on the user's session.

use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::activity::{pid_alive_with_start, process_start_time_ticks};

pub const DEFAULT_SIZE: (u32, u32) = (1280, 800);
const DIR_PREFIX: &str = "ldm-screen-";
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// Variables that point at the user's own session and must not reach programs on the screen.
const HOST_ONLY: [&str; 11] = [
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "XAUTHORITY",
    "SWAYSOCK",
    "I3SOCK",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "AT_SPI_BUS_ADDRESS",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
    "NO_AT_BRIDGE",
];

static ACTIVE: OnceLock<ScreenEnv> = OnceLock::new();

/// Everything a program needs to appear on a virtual screen, and what `screen list` shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenEnv {
    /// The server that owns the screen.
    pub pid: u32,
    pub start_time_ticks: u64,
    pub width: u32,
    pub height: u32,
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    pub swaysock: PathBuf,
    /// Xwayland's display, when it is installed.
    #[serde(default)]
    pub x_display: Option<String>,
}

impl ScreenEnv {
    pub fn bus_address(&self) -> String {
        bus_address(&self.runtime_dir)
    }

    pub fn wayland_socket(&self) -> PathBuf {
        self.runtime_dir.join(&self.wayland_display)
    }

    fn vars(&self) -> Vec<(&'static str, OsString)> {
        let mut v = base_vars(&self.runtime_dir);
        v.push(("WAYLAND_DISPLAY", self.wayland_display.clone().into()));
        v.push(("SWAYSOCK", self.swaysock.clone().into()));
        if let Some(d) = &self.x_display {
            v.push(("DISPLAY", d.clone().into()));
        }
        v
    }

    /// Make `cmd` run on this screen instead of the user's desktop.
    pub fn apply(&self, cmd: &mut Command) {
        for k in HOST_ONLY {
            cmd.env_remove(k);
        }
        cmd.envs(self.vars());
    }

    /// `argv` as a command on this screen that ends when its starter does.
    pub fn command(&self, argv: &[String], tie_to_parent: bool) -> Result<Command> {
        let (program, args) = argv.split_first().ok_or_else(|| anyhow!("empty argv"))?;
        let mut cmd = if tie_to_parent {
            tied_command(program)
        } else {
            Command::new(program)
        };
        cmd.args(args);
        self.apply(&mut cmd);
        if let Some(home) = std::env::var_os("HOME") {
            cmd.current_dir(home);
        }
        Ok(cmd)
    }

    /// Start `argv` here; what it prints goes to the returned log file.
    pub fn launch(&self, argv: &[String]) -> Result<(tokio::process::Child, PathBuf)> {
        static SEQ: AtomicU32 = AtomicU32::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let log = self.runtime_dir.join(format!("app-{n}.log"));
        let file = log_file(&log)?;
        let mut cmd = self.command(argv, true)?;
        cmd.stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        let child = tokio::process::Command::from(cmd)
            .spawn()
            .with_context(|| format!("starting `{}`", argv[0]))?;
        Ok((child, log))
    }

    /// Start `argv` here for someone at a terminal: it outlives the caller and holds none of its
    /// streams, so a script that reads our output isn't kept waiting. Returns the pid and the log.
    pub fn launch_detached(&self, argv: &[String]) -> Result<(u32, PathBuf)> {
        use std::os::unix::process::CommandExt;
        let log = self
            .runtime_dir
            .join(format!("app-ext-{}.log", std::process::id()));
        let file = log_file(&log)?;
        let child = self
            .command(argv, false)?
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file)
            .process_group(0)
            .spawn()
            .with_context(|| format!("starting `{}`", argv[0]))?;
        Ok((child.id(), log))
    }

    fn info_path(dir: &Path) -> PathBuf {
        dir.join("screen.json")
    }

    fn alive(&self) -> bool {
        pid_alive_with_start(self.pid, self.start_time_ticks)
    }
}

/// The virtual screen this process serves, if any.
pub fn active() -> Option<&'static ScreenEnv> {
    ACTIVE.get()
}

/// Point a helper program (grim, wl-copy, swaymsg) at the virtual screen when there is one.
pub fn apply_active(cmd: &mut tokio::process::Command) {
    if let Some(env) = active() {
        env.apply(cmd.as_std_mut());
    }
}

/// `setpriv --pdeathsig` makes the kernel end the program with us, even after `kill -9`.
fn tied_command(program: &str) -> Command {
    let mut cmd = Command::new("setpriv");
    cmd.args(["--pdeathsig", "TERM", "--", program]);
    cmd
}

fn bus_address(dir: &Path) -> String {
    format!("unix:path={}", dir.join("bus").display())
}

fn base_vars(dir: &Path) -> Vec<(&'static str, OsString)> {
    vec![
        ("XDG_RUNTIME_DIR", dir.into()),
        ("DBUS_SESSION_BUS_ADDRESS", bus_address(dir).into()),
        ("XDG_CURRENT_DESKTOP", "sway".into()),
        ("XDG_SESSION_TYPE", "wayland".into()),
        // Accessibility on from the start, in the toolkits that ask for it.
        ("GNOME_ACCESSIBILITY", "1".into()),
        ("ACCESSIBILITY_ENABLED", "1".into()),
        ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1".into()),
        // The accessibility bus must start its registry itself: dbus-broker would ask the user's
        // systemd, which runs it in the user's own session.
        ("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon".into()),
        // No FUSE mounts inside our directory: it is deleted when the screen ends.
        ("GVFS_DISABLE_FUSE", "1".into()),
    ]
}

/// `WIDTHxHEIGHT`, or the default for an empty value.
pub fn parse_size(s: &str) -> Result<(u32, u32)> {
    if s.is_empty() || s == "default" {
        return Ok(DEFAULT_SIZE);
    }
    let parsed = s
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)));
    match parsed {
        Some((w, h)) if (640..=3840).contains(&w) && (480..=2160).contains(&h) => Ok((w, h)),
        _ => bail!("Invalid screen size `{s}` (expected e.g. 1280x800, from 640x480 to 3840x2160)"),
    }
}

fn sway_config(width: u32, height: u32) -> String {
    // `ready` tells us that sway is up, and which X display Xwayland got.
    format!(
        "output * resolution {width}x{height} position 0 0\n\
         workspace_layout tabbed\n\
         hide_edge_borders --i3 none\n\
         default_border none\n\
         default_floating_border none\n\
         focus_follows_mouse no\n\
         focus_on_window_activation focus\n\
         swaynag_command -\n\
         exec printf '%s\\n%s\\n%s\\n' \"$WAYLAND_DISPLAY\" \"$SWAYSOCK\" \"$DISPLAY\" \
         > \"$XDG_RUNTIME_DIR/ready.tmp\" && mv \"$XDG_RUNTIME_DIR/ready.tmp\" \"$XDG_RUNTIME_DIR/ready\"\n"
    )
}

fn host_runtime_dir() -> Result<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))
}

/// A running virtual screen; ends when dropped.
pub struct VirtualScreen {
    dir: PathBuf,
    bus: Child,
    sway: Child,
}

impl VirtualScreen {
    /// Start a screen and make it this process's [`active`] one. Call it on the main thread: the
    /// programs are tied to the thread that starts them.
    pub fn start(width: u32, height: u32) -> Result<Self> {
        let base = host_runtime_dir()?;
        remove_dead(&base);
        let pid = std::process::id();
        let dir = base.join(format!("{DIR_PREFIX}{pid}"));
        remove_screen_dir(&dir);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        std::fs::write(dir.join("sway.conf"), sway_config(width, height))?;

        let bus = match start_bus(&dir) {
            Ok(b) => b,
            Err(e) => {
                remove_screen_dir(&dir);
                return Err(e);
            }
        };
        let mut screen = Self {
            sway: match start_sway(&dir, false) {
                Ok(c) => c,
                Err(e) => {
                    end(bus);
                    remove_screen_dir(&dir);
                    return Err(e);
                }
            },
            dir,
            bus,
        };
        let ready = match screen.wait_ready() {
            Ok(r) => r,
            Err(_) => {
                // No usable GPU (containers, some drivers): draw in software.
                let _ = screen.sway.kill();
                let _ = screen.sway.wait();
                screen.sway = start_sway(&screen.dir, true)?;
                screen.wait_ready()?
            }
        };
        let [wayland_display, swaysock, x_display] = ready;
        let env = ScreenEnv {
            pid,
            start_time_ticks: process_start_time_ticks(pid).unwrap_or(0),
            width,
            height,
            runtime_dir: screen.dir.clone(),
            wayland_display,
            swaysock: swaysock.into(),
            x_display: Some(x_display).filter(|d| !d.is_empty()),
        };
        let json = serde_json::to_vec(&env)?;
        std::fs::write(ScreenEnv::info_path(&screen.dir), json)?;
        ACTIVE
            .set(env)
            .map_err(|_| anyhow!("this process already has a virtual screen"))?;
        Ok(screen)
    }

    fn wait_ready(&mut self) -> Result<[String; 3]> {
        let ready = self.dir.join("ready");
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Ok(text) = std::fs::read_to_string(&ready) {
                let mut lines = text.lines().map(str::to_string);
                let mut next = || lines.next().unwrap_or_default();
                return Ok([next(), next(), next()]);
            }
            if let Some(status) = self.sway.try_wait()? {
                bail!(
                    "sway ended while starting ({status}): {}",
                    log_tail(&self.dir.join("sway.log"))
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "sway did not start within {} s: {}",
                    START_TIMEOUT.as_secs(),
                    log_tail(&self.dir.join("sway.log"))
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for VirtualScreen {
    fn drop(&mut self) {
        // The compositor first, so programs see their display close and can exit.
        for child in [&mut self.sway, &mut self.bus] {
            terminate(child);
        }
        end_leftovers(&self.dir);
        remove_screen_dir(&self.dir);
    }
}

/// End programs that outlived their screen (D-Bus services, detached helpers). They are recognised
/// by the screen's own runtime directory in their environment, which nothing else has.
fn end_leftovers(dir: &Path) {
    use rustix::process::{Pid, Signal, kill_process};
    let mut want = b"XDG_RUNTIME_DIR=".to_vec();
    want.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str()));
    let find = || -> Vec<Pid> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&pid| pid as u32 != std::process::id())
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/environ"))
                    .is_ok_and(|env| env.split(|&b| b == 0).any(|v| v == want))
            })
            .filter_map(Pid::from_raw)
            .collect()
    };
    for signal in [Signal::TERM, Signal::KILL] {
        for _ in 0..15 {
            let left = find();
            if left.is_empty() {
                return;
            }
            for pid in left {
                let _ = kill_process(pid, signal);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn end(mut child: Child) {
    terminate(&mut child);
}

fn terminate(child: &mut Child) {
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    for _ in 0..50 {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn log_file(path: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

/// The last lines of a log, for an error message.
pub fn log_tail(path: &Path) -> String {
    let mut text = String::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        text = String::from_utf8_lossy(&buf).into_owned();
    }
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(4)..].join(" | ");
    let skip = tail.chars().count().saturating_sub(500);
    tail.chars().skip(skip).collect()
}

fn spawn_tied(program: &str, args: &[&str], dir: &Path, log: &str) -> Result<Child> {
    let mut cmd = tied_command(program);
    for k in HOST_ONLY {
        cmd.env_remove(k);
    }
    let file = log_file(&dir.join(log))?;
    cmd.args(args)
        .envs(base_vars(dir))
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    cmd.spawn()
        .with_context(|| format!("starting {program} through setpriv (util-linux)"))
}

fn start_bus(dir: &Path) -> Result<Child> {
    require_program("dbus-daemon", "dbus")?;
    let addr = format!("--address={}", bus_address(dir));
    let mut child = spawn_tied(
        "dbus-daemon",
        &["--session", "--nofork", "--nopidfile", &addr],
        dir,
        "dbus.log",
    )?;
    let deadline = Instant::now() + START_TIMEOUT;
    while !dir.join("bus").exists() {
        if child.try_wait()?.is_some() || Instant::now() >= deadline {
            terminate(&mut child);
            bail!(
                "dbus-daemon did not start: {}",
                log_tail(&dir.join("dbus.log"))
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(child)
}

/// Runs sway with the given arguments and ends it when told to end. The second `wait` is for the
/// first one being interrupted by the signal.
const SWAY_KEEPER: &str = r#"sway "$@" & p=$!
trap 'kill "$p" 2>/dev/null' TERM INT HUP
wait "$p"; s=$?
if kill -0 "$p" 2>/dev/null; then wait "$p"; s=$?; fi
exit "$s""#;

fn start_sway(dir: &Path, software: bool) -> Result<Child> {
    require_program("sway", "sway")?;
    let conf = dir.join("sway.conf");
    let conf = conf.to_string_lossy();
    // Distributions give sway `cap_sys_nice`. For a program with file capabilities the kernel clears
    // the parent-death signal, so sway would outlive us after a crash: a shell keeps that signal and
    // passes it on. Without new privileges sway stays readable in /proc, for `end_leftovers`.
    let mut cmd = Command::new("setpriv");
    cmd.args(["--no-new-privs", "--pdeathsig", "TERM", "--"])
        .args(["sh", "-c", SWAY_KEEPER, "sway"]);
    for k in HOST_ONLY {
        cmd.env_remove(k);
    }
    let file = log_file(&dir.join("sway.log"))?;
    cmd.args(["--unsupported-gpu", "-c", &conf])
        .envs(base_vars(dir))
        .env("WLR_BACKENDS", "headless")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .env("WLR_HEADLESS_OUTPUTS", "1")
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    if software {
        cmd.env("WLR_RENDERER", "pixman");
    }
    cmd.spawn()
        .context("starting sway through setpriv (util-linux)")
}

pub fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(|p| p.is_file());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn require_program(name: &str, package: &str) -> Result<()> {
    if find_program(name).is_none() {
        bail!(
            "the virtual screen needs `{name}`, which is not installed (package `{package}`, e.g. `sudo pacman -S {package}` or `sudo apt install {package}`)"
        );
    }
    Ok(())
}

/// Delete a screen's directory without ever crossing into something mounted inside it.
fn remove_screen_dir(dir: &Path) {
    fn walk(dir: &Path, dev: u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            // `symlink_metadata`: a link is removed itself, never followed.
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.dev() != dev => {}
                Ok(m) if m.is_dir() => walk(&path, dev),
                Ok(_) => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(_) => {}
            }
        }
        let _ = std::fs::remove_dir(dir);
    }
    if let Ok(m) = std::fs::symlink_metadata(dir)
        && m.is_dir()
        && m.uid() == crate::activity::current_uid()
    {
        walk(dir, m.dev());
    }
}

fn screen_dirs(base: &Path) -> Vec<(u32, PathBuf)> {
    std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid = e
                .file_name()
                .to_str()?
                .strip_prefix(DIR_PREFIX)?
                .parse()
                .ok()?;
            Some((pid, e.path()))
        })
        .collect()
}

fn read_info(dir: &Path) -> Option<ScreenEnv> {
    serde_json::from_slice(&std::fs::read(ScreenEnv::info_path(dir)).ok()?).ok()
}

/// Remove what servers that were killed left behind.
fn remove_dead(base: &Path) {
    for (pid, dir) in screen_dirs(base) {
        let alive = match read_info(&dir) {
            Some(env) => env.alive(),
            None => crate::activity::pid_alive(pid),
        };
        if !alive {
            end_leftovers(&dir);
            remove_screen_dir(&dir);
        }
    }
}

/// Virtual screens of all running servers, oldest first.
pub fn list() -> Result<Vec<ScreenEnv>> {
    let mut v: Vec<ScreenEnv> = screen_dirs(&host_runtime_dir()?)
        .iter()
        .filter_map(|(_, d)| read_info(d))
        .filter(ScreenEnv::alive)
        .collect();
    v.sort_by_key(|e| (e.start_time_ticks, e.pid));
    Ok(v)
}

/// The screen of server `pid`, or the only one running.
pub fn pick(pid: Option<u32>) -> Result<ScreenEnv> {
    let mut all = list()?;
    if let Some(pid) = pid {
        return all
            .into_iter()
            .find(|e| e.pid == pid)
            .ok_or_else(|| anyhow!("no virtual screen with pid {pid} (see `screen list`)"));
    }
    match all.len() {
        0 => bail!(
            "no virtual screen is running (an agent's server starts one with `serve --virtual-screen`)"
        ),
        1 => Ok(all.remove(0)),
        n => bail!("{n} virtual screens are running: choose one with --pid (see `screen list`)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &Path) -> ScreenEnv {
        ScreenEnv {
            pid: 1,
            start_time_ticks: 0,
            width: 1280,
            height: 800,
            runtime_dir: dir.into(),
            wayland_display: "wayland-1".into(),
            swaysock: dir.join("sway.sock"),
            x_display: None,
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("default").unwrap(), DEFAULT_SIZE);
        assert_eq!(parse_size("1600x1000").unwrap(), (1600, 1000));
        for bad in ["1600", "0x0", "99999x800", "axb", "1280x"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn programs_get_the_screen_and_not_the_users_session() {
        let e = env(Path::new("/run/x"));
        let cmd = e
            .command(&["app".to_string(), "a b".to_string()], true)
            .unwrap();
        let get = |k: &str| {
            cmd.get_envs()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        assert_eq!(get("WAYLAND_DISPLAY"), Some(Some("wayland-1".into())));
        assert_eq!(get("XDG_RUNTIME_DIR"), Some(Some("/run/x".into())));
        assert_eq!(
            get("DBUS_SESSION_BUS_ADDRESS"),
            Some(Some("unix:path=/run/x/bus".into()))
        );
        // Removed, not inherited.
        assert_eq!(get("DISPLAY"), Some(None));
        assert_eq!(get("HYPRLAND_INSTANCE_SIGNATURE"), Some(None));
        assert_eq!(cmd.get_program(), "setpriv");
        assert_eq!(cmd.get_args().last().unwrap(), "a b");
        assert!(e.command(&[], true).is_err());
    }

    #[test]
    fn cleanup_does_not_follow_links() {
        let base = std::env::temp_dir().join(format!("ldm-screen-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outside = base.join("outside");
        let dir = base.join("ldm-screen-1");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::write(dir.join("sub/f"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        remove_screen_dir(&dir);
        assert!(!dir.exists());
        assert!(outside.join("keep").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn info_of_dead_servers_is_dropped() {
        let base = std::env::temp_dir().join(format!("ldm-screen-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("ldm-screen-4000000");
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = env(&dir);
        e.pid = 4_000_000;
        std::fs::write(ScreenEnv::info_path(&dir), serde_json::to_vec(&e).unwrap()).unwrap();
        assert_eq!(read_info(&dir), Some(e));
        remove_dead(&base);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
