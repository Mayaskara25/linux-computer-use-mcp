//! `desktop_terminal`: read and type in a terminal without focus, through the control channel of
//! tmux, kitty or WezTerm. Off unless `serve --terminals` names the program.
//!
//! Which pane a window shows is never guessed: when it isn't certain, the call is refused. Nothing
//! is typed into a terminal the server or its client runs in, or at a password prompt.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::input_access::InputAccess;
use super::{
    ClientSession, activity, confirm_gate_match, journal, screen_request,
    target_window_block_reason, text_content, window,
};
use crate::types::WindowInfo;

const DEFAULT_LINES: u64 = 40;
const MAX_LINES: u64 = 200;
const MAX_TEXT: usize = 4000;
const MAX_KEYS: usize = 20;
/// Generous: a busy machine can take seconds to start a program.
const RUN_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT: u64 = 1 << 20;
/// After input, the screen is read until it stays the same for [`QUIET_POLLS`] polls.
const POLL: Duration = Duration::from_millis(100);
const QUIET_POLLS: usize = 3;
const MAX_POLLS: usize = 20;
/// Programs that show another terminal inside this one: what is typed could land anywhere.
const MULTIPLEXERS: [&str; 5] = ["tmux", "screen", "zellij", "dtach", "abduco"];

/// Agent programs: input there could answer an agent's permission prompt, also our client's own when
/// its window is only the front end of a background process.
const AGENTS: [&str; 14] = [
    "claude",
    "codex",
    "gemini",
    "opencode",
    "aider",
    "goose",
    "amp",
    "crush",
    "cursor-agent",
    "copilot",
    "qwen",
    "droid",
    "agy",
    "saathi",
];

/// The terminal programs the user turned on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Terminals {
    pub tmux: bool,
    pub kitty: bool,
    pub wezterm: bool,
}

impl Terminals {
    pub fn parse(spec: &str) -> Result<Self> {
        let mut t = Self::default();
        for name in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match name {
                "tmux" => t.tmux = true,
                "kitty" => t.kitty = true,
                "wezterm" => t.wezterm = true,
                other => bail!("--terminals: unknown `{other}` (tmux, kitty, wezterm)"),
            }
        }
        Ok(t)
    }

    pub fn any(self) -> bool {
        self.tmux || self.kitty || self.wezterm
    }
}

pub(super) struct Config {
    enabled: RwLock<Terminals>,
    host: RwLock<Arc<dyn Host>>,
    /// Text typed into a pane and not yet submitted, for `--confirm-before`.
    typed: Mutex<HashMap<String, String>>,
    // Armed before sending text, so dropping a future on Stop also leaves the pane guarded.
    interrupted: Mutex<HashSet<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: RwLock::default(),
            host: RwLock::new(Arc::new(System)),
            typed: Mutex::default(),
            interrupted: Mutex::default(),
        }
    }
}

impl Config {
    pub(super) fn set(&self, enabled: Terminals) {
        *self.enabled.write().unwrap_or_else(|e| e.into_inner()) = enabled;
    }

    pub(super) fn enabled(&self) -> Terminals {
        *self.enabled.read().unwrap_or_else(|e| e.into_inner())
    }

    fn host(&self) -> Arc<dyn Host> {
        Arc::clone(&self.host.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn interrupted(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.interrupted.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn typed(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.typed.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Listed in `tools/list` only when a terminal program is turned on.
pub(crate) fn tool_definition() -> Value {
    json!({
        "name": "desktop_terminal",
        "description": "Read a terminal's screen, or type into it, without focusing it. Returns the screen.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "window_id": { "type": "string" },
                "text": { "type": "string", "description": "Typed literally." },
                "submit": { "type": "boolean", "description": "Then press Enter." },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "enter tab escape up down left right backspace pageup pagedown home end ctrl+a..z"
                },
                "lines": { "type": "integer", "description": "Last N lines (40, max 200)." }
            },
            "required": ["window_id"]
        }
    })
}

#[derive(Debug, Clone, Default)]
pub(super) struct Proc {
    pid: i32,
    ppid: i32,
    /// Controlling terminal as a device number, 0 for none.
    tty: u64,
    /// Foreground process group of that terminal.
    tpgid: i32,
    comm: String,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Tty {
    dev: u64,
    /// Echo off while reading whole lines: a password prompt.
    password: bool,
}

/// What the tool needs from the system; the tests fake it.
#[async_trait]
pub(super) trait Host: Send + Sync {
    /// Run a program without a shell. `env` entries with `None` are removed.
    async fn run(
        &self,
        argv: &[String],
        env: &[(&str, Option<String>)],
        stdin: Option<&str>,
    ) -> Result<String>;
    fn procs(&self) -> Vec<Proc>;
    fn cwd(&self, pid: i32) -> Option<String>;
    fn env_var(&self, pid: i32, key: &str) -> Option<String>;
    fn tty(&self, path: &str) -> Result<Tty>;
    /// The tmux server socket of this user.
    fn tmux_socket(&self) -> Result<PathBuf>;
    /// The process listening on a Unix socket of this user (`@name` = abstract).
    fn listener(&self, path: &str) -> Result<i32>;
}

struct System;

fn own_socket(path: &Path) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("No socket {}", path.display()))?;
    if !meta.file_type().is_socket() || meta.uid() != activity::current_uid() {
        bail!("{} is not a socket of this user", path.display());
    }
    Ok(())
}

#[async_trait]
impl Host for System {
    async fn run(
        &self,
        argv: &[String],
        env: &[(&str, Option<String>)],
        stdin: Option<&str>,
    ) -> Result<String> {
        use std::process::Stdio;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let program = &argv[0];
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(&argv[1..])
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!("`{program}` is not installed (or not in PATH)")
            } else {
                anyhow!("could not start `{program}`: {e}")
            }
        })?;
        let (mut input, output, errors) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let all = async {
            if let (Some(mut pipe), Some(text)) = (input.take(), stdin) {
                pipe.write_all(text.as_bytes()).await?;
            }
            let read_out = async {
                if let Some(o) = output {
                    o.take(MAX_OUTPUT).read_to_end(&mut out).await?;
                }
                std::io::Result::Ok(())
            };
            let read_err = async {
                if let Some(e) = errors {
                    e.take(4096).read_to_end(&mut err).await?;
                }
                std::io::Result::Ok(())
            };
            let (a, b) = tokio::join!(read_out, read_err);
            a?;
            b?;
            anyhow::Ok(child.wait().await?)
        };
        let status = tokio::time::timeout(RUN_TIMEOUT, all)
            .await
            .map_err(|_| anyhow!("`{program}` did not answer in {RUN_TIMEOUT:?}"))??;
        if !status.success() {
            let why = String::from_utf8_lossy(&err);
            bail!(
                "`{program}` failed: {}",
                why.lines().next().unwrap_or("no message")
            );
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn procs(&self) -> Vec<Proc> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| {
                let pid: i32 = e.file_name().to_str()?.parse().ok()?;
                parse_stat(pid, &std::fs::read_to_string(e.path().join("stat")).ok()?)
            })
            .collect()
    }

    fn cwd(&self, pid: i32) -> Option<String> {
        let path = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        Some(path.display().to_string())
    }

    fn env_var(&self, pid: i32, key: &str) -> Option<String> {
        let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        env.split(|b| *b == 0).find_map(|entry| {
            let rest = entry.strip_prefix(key.as_bytes())?.strip_prefix(b"=")?;
            String::from_utf8(rest.to_vec()).ok()
        })
    }

    fn tty(&self, path: &str) -> Result<Tty> {
        use rustix::fs::{Mode, OFlags};
        use rustix::termios::LocalModes;
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .with_context(|| format!("Could not open {path}"))?;
        let dev = rustix::fs::fstat(&fd)?.st_rdev;
        let modes = rustix::termios::tcgetattr(&fd)
            .with_context(|| format!("Could not read the settings of {path}"))?
            .local_modes;
        Ok(Tty {
            dev,
            password: !modes.contains(LocalModes::ECHO) && modes.contains(LocalModes::ICANON),
        })
    }

    fn tmux_socket(&self) -> Result<PathBuf> {
        let dir = std::env::var_os("TMUX_TMPDIR")
            .filter(|d| !d.is_empty())
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        let path = dir.join(format!("tmux-{}/default", activity::current_uid()));
        own_socket(&path).context("No tmux server is running")?;
        Ok(path)
    }

    fn listener(&self, path: &str) -> Result<i32> {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixStream};
        let stream = match path.strip_prefix('@') {
            Some(name) => {
                UnixStream::connect_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)
            }
            None => {
                own_socket(Path::new(path))?;
                UnixStream::connect(path)
            }
        }
        .with_context(|| format!("Could not connect to {path}"))?;
        let cred = rustix::net::sockopt::socket_peercred(&stream)?;
        if cred.uid.as_raw() != activity::current_uid() {
            bail!("{path} belongs to another user");
        }
        Ok(cred.pid.as_raw_nonzero().get())
    }
}

/// `/proc/<pid>/stat`: `pid (comm) state ppid pgrp session tty_nr tpgid ...`.
fn parse_stat(pid: i32, stat: &str) -> Option<Proc> {
    let (head, tail) = stat.rsplit_once(')')?;
    let comm = head.split_once('(')?.1.to_string();
    let mut fields = tail.split_ascii_whitespace().skip(1);
    let ppid = fields.next()?.parse().ok()?;
    let mut fields = fields.skip(2);
    let tty: i64 = fields.next()?.parse().ok()?;
    let tpgid = fields.next()?.parse().ok()?;
    let tty = tty as u32;
    let dev = if tty == 0 {
        0
    } else {
        rustix::fs::makedev((tty >> 8) & 0xfff, (tty & 0xff) | ((tty >> 12) & 0xfff00))
    };
    Some(Proc {
        pid,
        ppid,
        tty: dev,
        tpgid,
        comm,
    })
}

fn find(procs: &[Proc], pid: i32) -> Option<&Proc> {
    procs.iter().find(|p| p.pid == pid)
}

/// `pid` and its parents up to init. `None` when the chain can't be followed.
fn ancestors(procs: &[Proc], pid: i32) -> Option<Vec<&Proc>> {
    let mut chain = vec![find(procs, pid)?];
    while chain.last()?.ppid > 1 && chain.len() < 100 {
        chain.push(find(procs, chain.last()?.ppid)?);
    }
    Some(chain)
}

fn descends(procs: &[Proc], pid: i32, from: i32) -> bool {
    ancestors(procs, pid).is_some_and(|c| c.iter().any(|p| p.pid == from))
}

/// The terminals opened directly under `root` (one per tab or split): the first one on each way
/// down that is not `root`'s own.
fn tab_ttys(procs: &[Proc], root: i32) -> HashSet<u64> {
    let own = find(procs, root).map_or(0, |p| p.tty);
    let mut found = HashSet::new();
    let mut at = vec![root];
    while let Some(parent) = at.pop() {
        for p in procs.iter().filter(|p| p.ppid == parent && p.pid != root) {
            if p.tty == 0 || p.tty == own {
                at.push(p.pid);
            } else {
                found.insert(p.tty);
            }
        }
    }
    found
}

#[derive(Debug, Clone)]
enum Channel {
    Tmux { socket: String },
    Kitty { to: String },
    Wezterm { socket: String },
}

#[derive(Debug, Clone)]
struct Pane {
    channel: Channel,
    id: String,
    tty_path: String,
    /// The program the terminal started in the pane, 0 when not known.
    root: i32,
    cols: usize,
    /// Whether the program asked for bracketed paste (only tmux tells).
    bracketed: bool,
    /// Why typing would not reach the program as typed.
    blocked: Option<&'static str>,
}

impl Pane {
    fn key(&self) -> String {
        match &self.channel {
            Channel::Tmux { socket } => format!("tmux:{socket}:{}", self.id),
            Channel::Kitty { to } => format!("kitty:{to}:{}", self.id),
            Channel::Wezterm { socket } => format!("wezterm:{socket}:{}", self.id),
        }
    }

    /// The same place as before.
    fn is(&self, other: &Pane) -> bool {
        self.key() == other.key() && self.tty_path == other.tty_path
    }

    async fn call(&self, host: &dyn Host, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let (mut argv, env): (Vec<String>, Vec<(&str, Option<String>)>) = match &self.channel {
            Channel::Tmux { socket } => (tmux_argv(socket), tmux_env()),
            Channel::Kitty { to } => (kitty_argv(to), Vec::new()),
            Channel::Wezterm { socket } => (wezterm_argv(), wezterm_env(socket)),
        };
        argv.extend(args.iter().map(|s| s.to_string()));
        host.run(&argv, &env, stdin).await
    }

    /// The visible screen and the cursor's row in it.
    async fn screen(&self, host: &dyn Host) -> Result<(Vec<String>, Option<usize>)> {
        let (text, cursor) = match &self.channel {
            Channel::Tmux { .. } => {
                let row = self
                    .call(
                        host,
                        &["display-message", "-p", "-t", &self.id, "#{cursor_y}"],
                        None,
                    )
                    .await?;
                let text = self
                    .call(host, &["capture-pane", "-p", "-t", &self.id], None)
                    .await?;
                (text, row.trim().parse().ok())
            }
            Channel::Kitty { .. } => {
                let id = format!("id:{}", self.id);
                let raw = self
                    .call(
                        host,
                        &[
                            "get-text",
                            "--match",
                            &id,
                            "--extent",
                            "screen",
                            "--add-cursor",
                        ],
                        None,
                    )
                    .await?;
                strip_escapes(&raw)
            }
            Channel::Wezterm { .. } => {
                let text = self
                    .call(host, &["get-text", "--pane-id", &self.id], None)
                    .await?;
                (text, None)
            }
        };
        Ok((text.lines().map(str::to_string).collect(), cursor))
    }

    async fn send_text(&self, host: &dyn Host, text: &str) -> Result<()> {
        match &self.channel {
            Channel::Tmux { .. } if text.contains('\n') => {
                let buffer = format!("ldm-{}", std::process::id());
                self.call(host, &["load-buffer", "-b", &buffer, "-"], Some(text))
                    .await?;
                self.call(
                    host,
                    &["paste-buffer", "-p", "-d", "-b", &buffer, "-t", &self.id],
                    None,
                )
                .await?;
            }
            Channel::Tmux { .. } => {
                // tmux takes a `;` at the end of an argument as its command separator.
                let text = match text.strip_suffix(';') {
                    Some(rest) => format!("{rest}\\;"),
                    None => text.to_string(),
                };
                self.call(
                    host,
                    &["send-keys", "-t", &self.id, "-l", "--", &text],
                    None,
                )
                .await?;
            }
            Channel::Kitty { .. } => {
                let id = format!("id:{}", self.id);
                self.call(host, &["send-text", "--match", &id, "--stdin"], Some(text))
                    .await?;
            }
            Channel::Wezterm { .. } => {
                self.call(
                    host,
                    &["send-text", "--pane-id", &self.id, "--no-paste"],
                    Some(text),
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn send_key(&self, host: &dyn Host, key: Key) -> Result<()> {
        match &self.channel {
            Channel::Tmux { .. } => {
                self.call(host, &["send-keys", "-t", &self.id, &key.tmux()], None)
                    .await?;
            }
            Channel::Kitty { .. } => {
                let id = format!("id:{}", self.id);
                self.call(host, &["send-key", "--match", &id, &key.kitty()], None)
                    .await?;
            }
            Channel::Wezterm { .. } => {
                self.call(
                    host,
                    &["send-text", "--pane-id", &self.id, "--no-paste"],
                    Some(&key.bytes()),
                )
                .await?;
            }
        }
        Ok(())
    }
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn tmux_argv(socket: &str) -> Vec<String> {
    argv(&["tmux", "-u", "-S", socket])
}

fn tmux_env() -> Vec<(&'static str, Option<String>)> {
    vec![("TMUX", None), ("TMUX_PANE", None)]
}

fn kitty_argv(to: &str) -> Vec<String> {
    argv(&["kitten", "@", "--to", to, "--use-password", "never"])
}

fn wezterm_argv() -> Vec<String> {
    argv(&["wezterm", "cli", "--no-auto-start"])
}

fn wezterm_env(socket: &str) -> Vec<(&'static str, Option<String>)> {
    vec![("WEZTERM_UNIX_SOCKET", Some(socket.to_string()))]
}

/// The text without escape sequences, and the row of the last cursor position (`ESC [ r ; c H`).
fn strip_escapes(raw: &str) -> (String, Option<usize>) {
    let mut text = String::new();
    let mut row = None;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            if c != '\r' {
                text.push(c);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        if c == 'H' {
                            row = params
                                .split(';')
                                .next()
                                .and_then(|r| r.parse::<usize>().ok())
                                .and_then(|r| r.checked_sub(1));
                        }
                        break;
                    }
                    params.push(c);
                }
            }
            Some(']') => {
                for c in chars.by_ref() {
                    if c == '\x07' || c == '\\' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    (text, row)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Enter,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Backspace,
    PageUp,
    PageDown,
    Home,
    End,
    Ctrl(char),
}

impl Key {
    /// Name, tmux name, what a terminal sends.
    const NAMED: [(Key, &'static str, &'static str, &'static str); 12] = [
        (Key::Enter, "enter", "Enter", "\r"),
        (Key::Tab, "tab", "Tab", "\t"),
        (Key::Escape, "escape", "Escape", "\x1b"),
        (Key::Up, "up", "Up", "\x1b[A"),
        (Key::Down, "down", "Down", "\x1b[B"),
        (Key::Left, "left", "Left", "\x1b[D"),
        (Key::Right, "right", "Right", "\x1b[C"),
        (Key::Backspace, "backspace", "BSpace", "\x7f"),
        (Key::PageUp, "pageup", "PPage", "\x1b[5~"),
        (Key::PageDown, "pagedown", "NPage", "\x1b[6~"),
        (Key::Home, "home", "Home", "\x1b[H"),
        (Key::End, "end", "End", "\x1b[F"),
    ];

    fn parse(name: &str) -> Result<Self> {
        let lower = name.to_ascii_lowercase();
        if let Some(k) = Self::NAMED.iter().find(|k| k.1 == lower) {
            return Ok(k.0);
        }
        if let Some(letter) = lower.strip_prefix("ctrl+")
            && let [c @ b'a'..=b'z'] = letter.as_bytes()
        {
            return Ok(Key::Ctrl(*c as char));
        }
        bail!(
            "Unknown key `{name}`: enter, tab, escape, up, down, left, right, backspace, pageup, pagedown, home, end or ctrl+<letter>"
        )
    }

    fn row(self) -> Option<&'static (Key, &'static str, &'static str, &'static str)> {
        Self::NAMED.iter().find(|k| k.0 == self)
    }

    fn name(self) -> String {
        match self {
            Key::Ctrl(c) => format!("ctrl+{c}"),
            _ => self.row().map_or_else(String::new, |k| k.1.to_string()),
        }
    }

    fn tmux(self) -> String {
        match self {
            Key::Ctrl(c) => format!("C-{c}"),
            _ => self.row().map_or_else(String::new, |k| k.2.to_string()),
        }
    }

    fn kitty(self) -> String {
        match self {
            Key::PageUp => "page_up".into(),
            Key::PageDown => "page_down".into(),
            _ => self.name(),
        }
    }

    fn bytes(self) -> String {
        match self {
            Key::Ctrl(c) => char::from(c as u8 - b'a' + 1).to_string(),
            _ => self.row().map_or_else(String::new, |k| k.3.to_string()),
        }
    }

    /// Keys that run the line in a shell (Ctrl+J and Ctrl+M are newlines, Ctrl+O runs and
    /// fetches the next).
    fn submits(self) -> bool {
        matches!(self, Key::Enter | Key::Ctrl('j' | 'm' | 'o'))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Text(String),
    Key(Key),
}

/// The input a call asks for: `text`, then `keys`, then Enter for `submit`.
fn parse_steps(args: &Value) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    match args.get("text") {
        None | Some(Value::Null) => {}
        Some(Value::String(t)) if t.is_empty() => {}
        Some(Value::String(t)) => {
            if t.chars().count() > MAX_TEXT {
                bail!("`text` may be at most {MAX_TEXT} characters. No input was sent");
            }
            if let Some(c) = t.chars().find(|c| c.is_control() && *c != '\n') {
                bail!(
                    "`text` has a control character (U+{:04X}): use `keys` for keys. No input was sent",
                    u32::from(c)
                );
            }
            steps.push(Step::Text(t.clone()));
        }
        Some(_) => bail!("`text` must be a string"),
    }
    match args.get("keys") {
        None | Some(Value::Null) => {}
        Some(Value::Array(keys)) if keys.len() <= MAX_KEYS => {
            for k in keys {
                let name = k
                    .as_str()
                    .ok_or_else(|| anyhow!("`keys` must be strings"))?;
                steps.push(Step::Key(Key::parse(name)?));
            }
        }
        Some(_) => bail!("`keys` must be an array of at most {MAX_KEYS} key names"),
    }
    if args.get("submit").and_then(Value::as_bool) == Some(true) {
        steps.push(Step::Key(Key::Enter));
    }
    Ok(steps)
}

fn describe(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|s| match s {
            Step::Text(t) => {
                let short: String = t.chars().take(40).collect();
                let more = if t.chars().count() > 40 { "…" } else { "" };
                format!("type {short:?}{more}")
            }
            Step::Key(k) => format!("press {}", k.name()),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// For the journal.
pub(super) fn describe_ask(args: &Value) -> String {
    let window = args.get("window_id").and_then(Value::as_str).unwrap_or("?");
    let what = parse_steps(args).map_or_else(|_| "?".into(), |s| describe(&s));
    format!("terminal {window:?}: {what}")
}

/// Rough width of a line in cells.
fn cells(line: &str) -> usize {
    line.chars()
        .map(|c| if c >= '\u{1100}' { 2 } else { 1 })
        .sum()
}

/// The line the cursor is on, with the rows it wrapped from. Without a cursor, the whole screen.
fn cursor_line(screen: &[String], cursor: Option<usize>, cols: usize) -> String {
    let Some(row) = cursor else {
        return screen.join("\n");
    };
    let mut from = row;
    while from > 0
        && screen
            .get(from - 1)
            .is_some_and(|l| cells(l) + 1 >= cols.max(2))
    {
        from -= 1;
    }
    screen
        .get(from..=row.min(screen.len().saturating_sub(1)))
        .map_or_else(String::new, |rows| rows.concat())
}

// ---- which pane a window shows ----

struct TmuxClient {
    pid: i32,
    tty_path: String,
    pane: Pane,
}

async fn tmux_clients(host: &dyn Host) -> Result<Vec<TmuxClient>> {
    let socket = host.tmux_socket()?.display().to_string();
    let format = "#{client_pid} #{client_tty} #{client_control_mode} #{pane_id} #{pane_tty} #{pane_pid} #{pane_width} #{pane_in_mode} #{pane_synchronized} #{pane_input_off} #{bracket_paste_flag} #{client_flags}";
    let mut command = tmux_argv(&socket);
    command.extend(argv(&["list-clients", "-F", format]));
    let out = host.run(&command, &tmux_env(), None).await?;
    Ok(out
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            let [
                pid,
                tty,
                control,
                pane,
                pane_tty,
                pane_pid,
                cols,
                mode,
                sync,
                off,
                paste,
                flags,
            ] = f[..]
            else {
                return None;
            };
            if control == "1" {
                return None;
            }
            let blocked = if flags.split(',').any(|f| f == "active-pane") {
                Some("the tmux client has its own active pane")
            } else if mode != "0" && !mode.is_empty() {
                Some("the pane is in copy mode: keys would be tmux commands")
            } else if sync == "1" {
                Some("synchronize-panes is on: the input would go to other panes too")
            } else if off == "1" {
                Some("input to the pane is off")
            } else {
                None
            };
            Some(TmuxClient {
                pid: pid.parse().ok()?,
                tty_path: tty.to_string(),
                pane: Pane {
                    channel: Channel::Tmux {
                        socket: socket.clone(),
                    },
                    id: pane.to_string(),
                    tty_path: pane_tty.to_string(),
                    root: pane_pid.parse().ok()?,
                    cols: cols.parse().ok()?,
                    bracketed: paste == "1",
                    blocked,
                },
            })
        })
        .collect())
}

fn one_window<'a, T>(found: &'a [T], title: &str, of: impl Fn(&T) -> &str) -> Result<&'a T> {
    if let [one] = found {
        return Ok(one);
    }
    let named: Vec<&T> = found.iter().filter(|w| of(w) == title).collect();
    match named[..] {
        [one] => Ok(one),
        _ => bail!(
            "This terminal program has several windows and the title does not tell which is this one: not guessing. Give them different titles"
        ),
    }
}

async fn kitty_pane(
    host: &dyn Host,
    to: &str,
    win: &WindowInfo,
    windows: &[WindowInfo],
) -> Result<Pane> {
    let mut command = kitty_argv(to);
    command.push("ls".into());
    let out = host.run(&command, &[], None).await.context(
        "kitty did not answer (it needs `allow_remote_control socket-only` and `listen_on`)",
    )?;
    let list: Vec<Value> = serde_json::from_str(&out).context("Unexpected `kitten @ ls` output")?;
    let active = |v: &Value, key: &str| -> Option<Value> {
        v.get(key)?
            .as_array()?
            .iter()
            .find(|x| x["is_active"] == true)
            .cloned()
    };
    let shown: Vec<Value> = list
        .iter()
        .filter_map(|os| active(&active(os, "tabs")?, "windows"))
        .collect();
    let same_title = windows
        .iter()
        .filter(|w| w.pid == win.pid && w.title == win.title)
        .count();
    if shown.len() > 1 && same_title > 1 {
        bail!("Several windows of this kitty have the same title: not guessing which is this one");
    }
    let kw = one_window(&shown, &win.title, |w| {
        w["title"].as_str().unwrap_or_default()
    })?;
    let (Some(id), Some(pid)) = (kw["id"].as_i64(), kw["pid"].as_i64()) else {
        bail!("Unexpected `kitten @ ls` output");
    };
    let pid = i32::try_from(pid)?;
    let procs = host.procs();
    let dev = find(&procs, pid)
        .map(|p| p.tty)
        .filter(|t| *t != 0)
        .context("The kitty window's program has no terminal")?;
    let minor = rustix::fs::minor(dev);
    Ok(Pane {
        channel: Channel::Kitty { to: to.to_string() },
        id: id.to_string(),
        tty_path: format!("/dev/pts/{minor}"),
        root: pid,
        cols: kw["columns"].as_u64().unwrap_or(80) as usize,
        bracketed: false,
        blocked: None,
    })
}

async fn wezterm_pane(
    host: &dyn Host,
    socket: &str,
    win: &WindowInfo,
    windows: &[WindowInfo],
) -> Result<Pane> {
    let ask = async |what: &str| -> Result<Vec<Value>> {
        let mut command = wezterm_argv();
        command.extend(argv(&[what, "--format", "json"]));
        let out = host.run(&command, &wezterm_env(socket), None).await?;
        serde_json::from_str(&out).context("Unexpected `wezterm cli` output")
    };
    let panes = ask("list").await?;
    let mut os_windows: Vec<(i64, String)> = Vec::new();
    for p in &panes {
        let id = p["window_id"].as_i64().context("No window_id")?;
        if !os_windows.iter().any(|w| w.0 == id) {
            let title = p["window_title"].as_str().filter(|t| !t.is_empty());
            let title = title.or(p["title"].as_str()).unwrap_or_default();
            os_windows.push((id, title.to_string()));
        }
    }
    let same_title = windows
        .iter()
        .filter(|w| w.pid == win.pid && w.title == win.title)
        .count();
    if os_windows.len() > 1 && same_title > 1 {
        bail!("Several windows of this WezTerm have the same title: not guessing");
    }
    let (window_id, _) = one_window(&os_windows, &win.title, |w| &w.1)?;
    let of_window: Vec<&Value> = panes
        .iter()
        .filter(|p| p["window_id"].as_i64() == Some(*window_id))
        .collect();
    let tabs: HashSet<i64> = of_window
        .iter()
        .filter_map(|p| p["tab_id"].as_i64())
        .collect();
    // With several tabs only the focused pane says which one is shown.
    let pane = if tabs.len() == 1 {
        of_window.iter().find(|p| p["is_active"] == true).copied()
    } else {
        let focused: HashSet<i64> = ask("list-clients")
            .await?
            .iter()
            .filter_map(|c| c["focused_pane_id"].as_i64())
            .collect();
        let mut shown = of_window
            .iter()
            .filter(|p| p["pane_id"].as_i64().is_some_and(|i| focused.contains(&i)));
        shown.next().copied().filter(|_| shown.next().is_none())
    }
    .context("WezTerm does not tell which tab this window shows: not guessing")?;
    Ok(Pane {
        channel: Channel::Wezterm {
            socket: socket.to_string(),
        },
        id: pane["pane_id"].as_i64().context("No pane_id")?.to_string(),
        tty_path: pane["tty_name"]
            .as_str()
            .context("WezTerm gives no tty for the pane (a remote domain?)")?
            .to_string(),
        root: 0,
        cols: pane["size"]["cols"].as_u64().unwrap_or(80) as usize,
        bracketed: false,
        blocked: None,
    })
}

/// The socket a program that `terminal` started names in `var`, if `terminal` itself listens on it.
fn channel_socket(
    host: &dyn Host,
    procs: &[Proc],
    terminal: i32,
    var: &str,
) -> Option<(String, String)> {
    procs
        .iter()
        .filter(|p| p.pid != terminal && descends(procs, p.pid, terminal))
        .find_map(|p| {
            let value = host.env_var(p.pid, var)?;
            let path = value.strip_prefix("unix:").unwrap_or(&value).to_string();
            (host.listener(&path).ok()? == terminal).then_some((value, path))
        })
}

/// The pane `win` shows.
async fn pane_of(
    host: &dyn Host,
    on: Terminals,
    win: &WindowInfo,
    windows: &[WindowInfo],
) -> Result<Pane> {
    let pid = win
        .pid
        .filter(|p| *p > 1)
        .context("The window has no process ID: its terminal can't be found")?;
    let procs = host.procs();
    let mut pane = None;
    if on.kitty
        && let Some((to, _)) = channel_socket(host, &procs, pid, "KITTY_LISTEN_ON")
    {
        pane = Some(kitty_pane(host, &to, win, windows).await?);
    }
    if pane.is_none()
        && on.wezterm
        && let Some((_, socket)) = channel_socket(host, &procs, pid, "WEZTERM_UNIX_SOCKET")
    {
        pane = Some(wezterm_pane(host, &socket, win, windows).await?);
    }
    if let Some(pane) = pane {
        // tmux inside it: its client's terminal is this pane.
        if on.tmux && host.tmux_socket().is_ok() {
            let dev = host.tty(&pane.tty_path)?.dev;
            let inside = tmux_clients(host)
                .await?
                .into_iter()
                .find(|c| host.tty(&c.tty_path).is_ok_and(|t| t.dev == dev));
            if let Some(client) = inside {
                return Ok(client.pane);
            }
        }
        return Ok(pane);
    }
    const NONE: &str = "No terminal channel for this window. It must show a tmux session (--terminals tmux), or be a kitty with `listen_on` or a WezTerm that is turned on";
    if !on.tmux {
        bail!("{NONE}");
    }
    let mut clients: Vec<TmuxClient> = tmux_clients(host)
        .await
        .context(NONE)?
        .into_iter()
        .filter(|c| descends(&procs, c.pid, pid))
        .collect();
    let Some(client) = clients.pop() else {
        bail!("{NONE}");
    };
    if !clients.is_empty()
        || windows.iter().filter(|w| w.pid == win.pid).count() > 1
        || tab_ttys(&procs, pid) != HashSet::from([host.tty(&client.tty_path)?.dev])
    {
        bail!(
            "This terminal program has several windows, tabs or splits, so it is not certain which one this window shows: not guessing. Use a terminal window of its own for tmux"
        );
    }
    Ok(client.pane)
}

/// Refuse what must never be typed into `pane`. `client` is the socket client's pid: `None` for
/// stdio, whose client is this process's parent.
fn may_type(host: &dyn Host, pane: &Pane, client: Option<Option<i32>>, step: &Step) -> Result<()> {
    if let Some(why) = pane.blocked {
        bail!("Not typing: {why}. No input was sent");
    }
    let tty = host.tty(&pane.tty_path)?;
    let procs = host.procs();
    let in_pane = |p: &Proc| p.tty == tty.dev || p.pid == pane.root;
    let mut pids = vec![i32::try_from(std::process::id())?];
    if let Some(peer) = client {
        pids.push(peer.context(
            "Not typing: the client's process is unknown, so this could be its own terminal. No input was sent",
        )?);
    }
    for pid in pids {
        let chain = ancestors(&procs, pid).context(
            "Not typing: the processes above the client can't be read, so this could be its own terminal. No input was sent",
        )?;
        if chain.iter().any(|p| in_pane(p)) {
            bail!(
                "Not typing: this is the terminal that this server or your own client runs in, and an agent must never type into its own terminal. No input was sent"
            );
        }
    }
    if let Some(p) = procs.iter().find(|p| {
        p.tty == tty.dev
            && MULTIPLEXERS
                .iter()
                .any(|m| p.comm.split(':').next() == Some(m))
    }) {
        bail!(
            "Not typing: `{}` runs in this pane, and where input ends up inside it can't be checked (a tmux session in kitty or WezTerm needs --terminals tmux). No input was sent",
            p.comm
        );
    }
    if let Some(p) = procs
        .iter()
        .find(|p| p.tty == tty.dev && AGENTS.contains(&p.comm.as_str()))
    {
        bail!(
            "Not typing: the agent program `{}` runs in this terminal, and input there could answer its permission prompts. No input was sent",
            p.comm
        );
    }
    if tty.password && *step != Step::Key(Key::Ctrl('c')) {
        bail!(
            "Not typing: the terminal is asking for a password (echo is off). The user must type it; only ctrl+c is allowed. No input was sent"
        );
    }
    Ok(())
}

impl ClientSession {
    pub(super) async fn tool_terminal(
        &mut self,
        args: &Value,
        input: &mut InputAccess<'_>,
        batch_activity: Option<&mut Option<activity::ActivityGuard>>,
    ) -> Result<Vec<Value>> {
        let daemon = Arc::clone(&self.daemon);
        let on = daemon.terminals.enabled();
        if !on.any() {
            bail!("desktop_terminal is off: the user starts the server with --terminals");
        }
        let steps = parse_steps(args)?;
        let typing = !steps.is_empty();
        let lines = match args.get("lines") {
            None | Some(Value::Null) => DEFAULT_LINES,
            Some(v) => v
                .as_u64()
                .filter(|n| *n > 0)
                .context("`lines` must be a positive integer")?
                .min(MAX_LINES),
        };
        if typing {
            daemon.require_writable("desktop_terminal").await?;
        }
        let mut windows = daemon.backend.list_windows().await?;
        let mut win = window::named_window(&windows, args)?.clone();
        // The app's turn, unless a batch already holds the input.
        let _turn;
        if typing {
            self.terminal_guards(&windows, &win)?;
            if input.is_none() {
                _turn = InputAccess::background(&daemon, &win).await;
                // Others ran while this waited.
                daemon.require_writable("desktop_terminal").await?;
                windows = daemon.backend.list_windows().await?;
                win = window::named_window(&windows, args)?.clone();
                self.terminal_guards(&windows, &win)?;
            }
        }
        let host = daemon.terminals.host();
        let pane = pane_of(&*host, on, &win, &windows).await?;
        if let Some(first) = steps.first() {
            may_type(&*host, &pane, self.peer, first)?;
            if steps
                .iter()
                .any(|s| matches!(s, Step::Text(t) if t.contains('\n')))
                && !pane.bracketed
            {
                bail!(
                    "Not typing: several lines need bracketed paste, which the program in the pane has not turned on (or only tmux can tell). Send one line at a time with submit:true. No input was sent"
                );
            }
            // Before anything is typed: `submit` must not leave a line it may not run.
            if let [Step::Text(text), Step::Key(Key::Enter)] = &steps[..] {
                self.terminal_confirm(&*host, &pane, text).await?;
            }
        }

        let kind = if typing {
            activity::Activity::Background
        } else if daemon.activity.publishing() {
            self.overlay_activity(
                "desktop_terminal",
                args,
                activity::Activity::Observing,
                Some(&windows),
            )
            .await
        } else {
            activity::Activity::Observing
        };
        self.track_status("desktop_terminal", args, kind);
        let guard = daemon
            .activity
            .begin_for(kind, &win.class, &self.client_name);
        let mut _own = None;
        match batch_activity {
            Some(slot) => {
                slot.get_or_insert(guard);
            }
            None => _own = Some(guard),
        }

        let sent = if typing {
            let started = tokio::time::Instant::now();
            let entry = self.journal_begin("desktop_terminal", args).await;
            let result = self
                .terminal_send(&*host, on, args, &win, &pane, &steps)
                .await;
            let report = match &result {
                Ok(()) => Ok(text_content("sent".into())),
                Err(e) => Err(anyhow!("{e:#}")),
            };
            self.journal_end(started, entry, &report);
            result?;
            true
        } else {
            false
        };

        let (mut screen, cursor) = if sent {
            wait_quiet(&*host, &pane).await?
        } else {
            pane.screen(&*host).await?
        };
        while screen.last().is_some_and(|l| l.trim().is_empty()) {
            screen.pop();
        }
        let from = screen.len().saturating_sub(lines as usize);
        let procs = host.procs();
        let tty = host.tty(&pane.tty_path)?.dev;
        let front = procs
            .iter()
            .find(|p| p.tty == tty && p.pid == p.tpgid)
            .or_else(|| find(&procs, pane.root));
        let mut header = format!("[{}", front.map_or("unknown program", |p| p.comm.as_str()));
        if let Some(cwd) = front
            .and_then(|p| host.cwd(p.pid))
            .or_else(|| host.cwd(pane.root))
        {
            header.push_str(&format!(" · {cwd}"));
        }
        if let Some(row) = cursor.filter(|r| *r >= from) {
            header.push_str(&format!(" · cursor line {}", row - from + 1));
        }
        let mut text = format!("{header}]\n{}", screen[from..].join("\n"));
        if sent && self.journal.take_hint() {
            text.push('\n');
            text.push_str(journal::REVIEW_HINT);
        }
        Ok(text_content(text))
    }

    /// Handover confinement and `--allow-workspace` on the window that shows the pane.
    fn terminal_guards(&self, windows: &[WindowInfo], win: &WindowInfo) -> Result<()> {
        if let Some(ho) = self.daemon.screen_requests.active_handover() {
            if ho.session_id != self.session_id {
                bail!("{}", screen_request::HANDOVER_OTHER_SESSION_BLOCK);
            }
            if !ho.matches_window(win) {
                bail!(
                    "Input blocked: during a handover, only `{}` ({}) may be typed into",
                    ho.window_class,
                    ho.window_id
                );
            }
        }
        let allowed = self.daemon.allowed_workspaces();
        if let Some(why) = target_window_block_reason(&allowed, windows, Some(&win.id)) {
            bail!("{why}");
        }
        Ok(())
    }

    /// `--confirm-before` against the line that Enter would run.
    async fn terminal_confirm(&self, host: &dyn Host, pane: &Pane, adding: &str) -> Result<()> {
        let labels = self.daemon.confirm_before();
        if labels.is_empty() {
            return Ok(());
        }
        let (screen, cursor) = pane
            .screen(host)
            .await
            .context("Can't read the line to check it for --confirm-before")?;
        let line = cursor_line(&screen, cursor, pane.cols);
        let typed = self.daemon.terminals.typed().get(&pane.key()).cloned();
        let typed = typed.unwrap_or_default();
        // On screen and as typed: each can hold what the other has not.
        for text in [format!("{line}{adding}"), format!("{typed}{adding}")] {
            if let Some(label) = confirm_gate_match(&labels, &text) {
                bail!(
                    "Running a line with `{label}` needs the user's approval (--confirm-before {}), and desktop_terminal can't ask for it: tell the user what you want to run and let them press Enter. Nothing was submitted",
                    labels.join("|"),
                );
            }
        }
        Ok(())
    }

    /// Type the steps, checking everything again right before each one.
    async fn terminal_send(
        &mut self,
        host: &dyn Host,
        on: Terminals,
        args: &Value,
        win: &WindowInfo,
        pane: &Pane,
        steps: &[Step],
    ) -> Result<()> {
        let key = pane.key();
        if self.daemon.terminals.interrupted().contains(&key)
            && !matches!(steps, [Step::Key(Key::Ctrl('c'))])
        {
            bail!(
                "An interrupted terminal call may have left unfinished input. Inspect the pane, then send ctrl+c alone to cancel the line before typing again."
            );
        }
        for (i, step) in steps.iter().enumerate() {
            let so_far = if i == 0 {
                String::new()
            } else {
                format!(" (already done: {})", describe(&steps[..i]))
            };
            let checked: Result<Pane> = async {
                if i > 0 {
                    // What the step before did must be on screen before it is judged.
                    wait_quiet(host, pane).await?;
                }
                self.daemon.activity.check_stop()?;
                if let Step::Key(k) = step
                    && k.submits()
                {
                    self.terminal_confirm(host, pane, "").await?;
                }
                let windows = self.daemon.backend.list_windows().await?;
                let now = window::named_window(&windows, args)?.clone();
                if now.id != win.id {
                    bail!("the window changed. No input was sent");
                }
                self.terminal_guards(&windows, &now)?;
                let again = pane_of(host, on, &now, &windows).await?;
                if !again.is(pane) {
                    bail!("the window shows another pane now. No input was sent");
                }
                may_type(host, &again, self.peer, step)?;
                Ok(again)
            }
            .await;
            let now = checked.map_err(|e| anyhow!("{e:#}{so_far}"))?;
            match step {
                Step::Text(t) => {
                    self.daemon.terminals.interrupted().insert(key.clone());
                    now.send_text(host, t).await?;
                    if !self.daemon.confirm_before().is_empty() {
                        let mut typed = self.daemon.terminals.typed();
                        let all = typed.entry(now.key()).or_default();
                        all.push_str(t);
                        let extra = all.chars().count().saturating_sub(MAX_TEXT);
                        *all = all.chars().skip(extra).collect();
                    }
                }
                Step::Key(k) => {
                    now.send_key(host, *k).await?;
                    if k.submits() || *k == Key::Ctrl('c') {
                        self.daemon.terminals.typed().remove(&now.key());
                        self.daemon.terminals.interrupted().remove(&key);
                    }
                }
            }
        }
        // A successful text-only call intentionally leaves input for the next call.
        self.daemon.terminals.interrupted().remove(&key);
        Ok(())
    }
}

/// The screen once it has stopped changing, or after about 2 s.
async fn wait_quiet(host: &dyn Host, pane: &Pane) -> Result<(Vec<String>, Option<usize>)> {
    let mut last = None;
    let mut same = 0;
    for _ in 0..MAX_POLLS {
        tokio::time::sleep(POLL).await;
        let now = pane.screen(host).await?;
        if last.as_ref() == Some(&now) {
            same += 1;
        } else {
            same = 0;
        }
        last = Some(now);
        if same >= QUIET_POLLS {
            break;
        }
    }
    last.context("No screen")
}

#[cfg(test)]
mod tests;
