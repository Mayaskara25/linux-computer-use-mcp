//! A fake machine: a process table, terminals and the replies of tmux, kitty and WezTerm. Nothing
//! is run.

use std::collections::VecDeque;

use image::RgbImage;

use super::super::SharedDaemon;
use super::*;
use crate::backends::CompositorBackend;
use crate::session_lock::{LockState, SessionLockGuard, StaticLockProbe};
use crate::types::Rect;

const DEV_CLIENT: u64 = 101;
const DEV_PANE: u64 = 102;
const DEV_OTHER: u64 = 103;

#[derive(Default)]
struct Machine {
    procs: Vec<Proc>,
    ttys: HashMap<String, Tty>,
    env: HashMap<(i32, String), String>,
    listeners: HashMap<String, i32>,
    /// `tmux list-clients` replies; the last one stays.
    clients: VecDeque<String>,
    kitty_ls: String,
    wezterm_list: String,
    wezterm_clients: String,
    screen: String,
    cursor: usize,
    /// Every program run that changes something: `argv` and then what it got on stdin.
    sent: Vec<String>,
}

#[derive(Default, Clone)]
struct Fake(Arc<Mutex<Machine>>);

impl Fake {
    fn set(&self, f: impl FnOnce(&mut Machine)) {
        f(&mut self.0.lock().unwrap());
    }

    fn sent(&self) -> Vec<String> {
        self.0.lock().unwrap().sent.clone()
    }
}

#[async_trait]
impl Host for Fake {
    async fn run(
        &self,
        argv: &[String],
        _env: &[(&str, Option<String>)],
        stdin: Option<&str>,
    ) -> Result<String> {
        let mut m = self.0.lock().unwrap();
        let has = |what: &str| argv.iter().any(|a| a == what);
        if argv[0] == "wezterm" && has("list-clients") {
            return Ok(m.wezterm_clients.clone());
        }
        if has("list-clients") {
            return Ok(if m.clients.len() > 1 {
                m.clients.pop_front().unwrap()
            } else {
                m.clients.front().cloned().unwrap_or_default()
            });
        }
        if has("display-message") {
            return Ok(format!("{}\n", m.cursor));
        }
        if has("capture-pane") || has("get-text") {
            let cursor = if argv[0] == "kitten" {
                format!("\x1b[?25h\x1b[{};3H\x1b[5 q", m.cursor + 1)
            } else {
                String::new()
            };
            return Ok(format!("{}{cursor}", m.screen));
        }
        if argv[0] == "kitten" && has("ls") {
            return Ok(m.kitty_ls.clone());
        }
        if argv[0] == "wezterm" && has("list") {
            return Ok(m.wezterm_list.clone());
        }
        let skip = if argv[0] == "tmux" { 4 } else { 1 };
        let mut line = argv[skip..].join(" ");
        if let Some(text) = stdin {
            line.push_str(&format!(" <{text:?}"));
        }
        m.sent.push(line);
        Ok(String::new())
    }

    fn procs(&self) -> Vec<Proc> {
        self.0.lock().unwrap().procs.clone()
    }
    fn cwd(&self, pid: i32) -> Option<String> {
        Some(format!("/home/u/{pid}"))
    }
    fn env_var(&self, pid: i32, key: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .env
            .get(&(pid, key.to_string()))
            .cloned()
    }
    fn tty(&self, path: &str) -> Result<Tty> {
        self.0
            .lock()
            .unwrap()
            .ttys
            .get(path)
            .copied()
            .context("no such tty")
    }
    fn tmux_socket(&self) -> Result<PathBuf> {
        if self.0.lock().unwrap().clients.is_empty() {
            bail!("No tmux server is running");
        }
        Ok(PathBuf::from("/s"))
    }
    fn listener(&self, path: &str) -> Result<i32> {
        self.0
            .lock()
            .unwrap()
            .listeners
            .get(path)
            .copied()
            .context("nobody listens")
    }
}

fn proc(pid: i32, ppid: i32, tty: u64, tpgid: i32, comm: &str) -> Proc {
    Proc {
        pid,
        ppid,
        tty,
        tpgid,
        comm: comm.into(),
    }
}

/// `list-clients` line: client 502 on pts/1, pane %0 on pts/2.
fn client(mode: u8, sync: u8, paste: u8) -> String {
    format!("502 /dev/pts/1 0 %0 /dev/pts/2 600 80 {mode} {sync} 0 {paste} attached,focused\n")
}

const SERVER_PARENT: i32 = 900;

/// A terminal window (pid 500) with a shell running a tmux client; the pane runs bash. This
/// server runs under pid 900 on a terminal of its own.
fn machine() -> Fake {
    let fake = Fake::default();
    let me = std::process::id() as i32;
    fake.set(|m| {
        m.procs = vec![
            proc(SERVER_PARENT, 1, DEV_OTHER, me, "agent"),
            proc(me, SERVER_PARENT, 0, -1, "linux-desktop-m"),
            proc(500, 1, 0, -1, "term"),
            proc(501, 500, DEV_CLIENT, 502, "zsh"),
            proc(502, 501, DEV_CLIENT, 502, "tmux: client"),
            proc(599, 1, 0, -1, "tmux: server"),
            proc(600, 599, DEV_PANE, 600, "bash"),
        ];
        for (path, dev) in [
            ("/dev/pts/1", DEV_CLIENT),
            ("/dev/pts/2", DEV_PANE),
            ("/dev/pts/3", DEV_OTHER),
        ] {
            m.ttys.insert(
                path.into(),
                Tty {
                    dev,
                    password: false,
                },
            );
        }
        m.clients = VecDeque::from([client(0, 0, 1)]);
        m.screen = "$ echo hi\nhi\n$ \n\n\n".into();
        m.cursor = 2;
    });
    fake
}

#[derive(Clone)]
struct Windows(Arc<Mutex<Vec<WindowInfo>>>);

#[async_trait]
impl CompositorBackend for Windows {
    fn name(&self) -> &'static str {
        "windows"
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn focus_window(&self, _id: &str) -> Result<()> {
        panic!("a terminal call must not focus");
    }
    async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
        Ok(RgbImage::new(4, 4))
    }
    async fn desktop_bounds(&self) -> Result<Rect> {
        Ok(Rect::new(0, 0, 1920, 1080))
    }
}

fn win(id: &str, pid: i32, title: &str, ws: &str) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        class: format!("class-{id}"),
        title: title.into(),
        workspace: ws.into(),
        rect: Rect::new(0, 0, 800, 600),
        focused: false,
        pid: Some(pid),
    }
}

struct World {
    fake: Fake,
    windows: Windows,
    daemon: Arc<SharedDaemon>,
    session: ClientSession,
    dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unlocked(daemon: &SharedDaemon, state: LockState) {
    daemon.set_lock_guard(SessionLockGuard::with_probe(
        Arc::new(StaticLockProbe(state)),
        Duration::ZERO,
    ));
}

fn world_with(tag: &str, read_only: bool, fake: Fake) -> World {
    let windows = Windows(Arc::new(Mutex::new(vec![win("t", 500, "term", "9")])));
    let dir = std::env::temp_dir().join(format!("ldm-term-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = SharedDaemon::with_state_dir(Box::new(windows.clone()), read_only, dir.clone());
    unlocked(&daemon, LockState::Unlocked);
    daemon.set_terminals(Terminals::parse("tmux,kitty,wezterm").unwrap());
    *daemon.terminals.host.write().unwrap() = Arc::new(fake.clone());
    let session = ClientSession::new(Arc::clone(&daemon), "test");
    World {
        fake,
        windows,
        daemon,
        session,
        dir,
    }
}

fn world(tag: &str) -> World {
    world_with(tag, false, machine())
}

impl World {
    async fn call(&mut self, name: &str, args: Value) -> (bool, String) {
        let r = self
            .session
            .handle_request(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }))
            .await
            .unwrap()["result"]
            .clone();
        (
            r["isError"] != true,
            r["content"][0]["text"].as_str().unwrap_or("").to_string(),
        )
    }

    async fn term(&mut self, mut args: Value) -> (bool, String) {
        if args.get("window_id").is_none() {
            args["window_id"] = json!("t");
        }
        self.call("desktop_terminal", args).await
    }

    /// The call is refused for `why` and nothing is sent.
    async fn refused(&mut self, args: Value, why: &str) {
        let before = self.fake.sent().len();
        let (ok, text) = self.term(args.clone()).await;
        assert!(!ok && text.contains(why), "{args} -> {why}: {text}");
        assert_eq!(self.fake.sent().len(), before, "{:?}", self.fake.sent());
    }
}

#[tokio::test(start_paused = true)]
async fn reads_the_screen_with_a_header() {
    let mut w = world("read");
    let (ok, text) = w.term(json!({})).await;
    assert!(ok, "{text}");
    assert_eq!(
        text,
        "[bash · /home/u/600 · cursor line 3]\n$ echo hi\nhi\n$ "
    );
    let (_, text) = w.term(json!({ "lines": 1 })).await;
    assert_eq!(text, "[bash · /home/u/600 · cursor line 1]\n$ ");
    assert!(w.fake.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn types_literally_submits_and_journals() {
    let mut w = world("type");
    let text = "echo \"$(id)\" 'é€' \\n;";
    let (ok, out) = w.term(json!({ "text": text, "submit": true })).await;
    assert!(ok && out.starts_with("[bash"), "{out}");
    assert_eq!(
        w.fake.sent(),
        [
            "send-keys -t %0 -l -- echo \"$(id)\" 'é€' \\n\\;",
            "send-keys -t %0 Enter"
        ]
    );
    let (ok, _) = w
        .term(json!({ "keys": ["ctrl+c", "pagedown", "Escape"] }))
        .await;
    assert!(ok);
    assert_eq!(
        w.fake.sent()[2..],
        [
            "send-keys -t %0 C-c",
            "send-keys -t %0 NPage",
            "send-keys -t %0 Escape"
        ]
    );
    let (_, review) = w.call("desktop_review", json!({})).await;
    assert!(
        review.contains("terminal \"t\": type \"echo") && review.contains("press enter"),
        "{review}"
    );
}

#[tokio::test(start_paused = true)]
async fn several_lines_need_bracketed_paste() {
    let mut w = world("paste");
    let (ok, out) = w.term(json!({ "text": "a\nb" })).await;
    assert!(ok, "{out}");
    let sent = w.fake.sent();
    assert!(sent[0].starts_with("load-buffer -b ldm-") && sent[0].ends_with("<\"a\\nb\""));
    assert!(sent[1].starts_with("paste-buffer -p -d"), "{sent:?}");
    w.fake
        .set(|m| m.clients = VecDeque::from([client(0, 0, 0)]));
    w.refused(json!({ "text": "a\nb" }), "bracketed paste")
        .await;
}

#[tokio::test(start_paused = true)]
async fn refuses_control_characters_and_unknown_keys() {
    let mut w = world("chars");
    for bad in ["a\u{1b}[200~", "a\r", "a\tb", "\u{3}", "a\u{9b}"] {
        w.refused(json!({ "text": bad }), "control character").await;
    }
    for bad in ["f1", "ctrl+1", "ctrl+shift+c", "-X", "C-c"] {
        w.refused(json!({ "keys": [bad] }), "Unknown key").await;
    }
    w.refused(json!({ "text": "x".repeat(MAX_TEXT + 1) }), "at most")
        .await;
}

#[tokio::test(start_paused = true)]
async fn read_only_stop_and_lock_leave_reading_only() {
    let mut w = world_with("ro", true, machine());
    w.refused(json!({ "text": "x" }), "Read-only").await;
    w.refused(json!({ "submit": true }), "Read-only").await;
    w.refused(json!({ "keys": ["ctrl+c"] }), "Read-only").await;
    assert!(w.term(json!({})).await.0);

    let mut w = world("lock");
    unlocked(&w.daemon, LockState::Locked);
    w.refused(json!({ "text": "x" }), "session is locked").await;
    unlocked(&w.daemon, LockState::Unlocked);
    activity::engage_stop(&w.dir).unwrap();
    w.refused(json!({ "text": "x" }), "panic stop").await;
    assert!(w.term(json!({})).await.0);
}

#[tokio::test(start_paused = true)]
async fn workspace_guard_is_on_the_window_that_shows_the_pane() {
    let mut w = world("ws");
    w.daemon.set_allowed_workspaces(vec!["1".into()]);
    w.refused(json!({ "text": "x" }), "allowed: 1").await;
    w.daemon.set_allowed_workspaces(vec!["9".into()]);
    assert!(w.term(json!({ "text": "x" })).await.0);
}

#[tokio::test(start_paused = true)]
async fn confirm_before_holds_back_enter() {
    let mut w = world("confirm");
    w.daemon.set_confirm_before("push|Publish");
    w.refused(json!({ "text": "git push", "submit": true }), "approval")
        .await;
    // Without Enter it may be typed; Enter is then refused, whichever way it is asked for.
    w.fake.set(|m| m.screen = "$ git push\n".into());
    w.fake.set(|m| m.cursor = 0);
    for args in [
        json!({ "submit": true }),
        json!({ "keys": ["enter"] }),
        json!({ "keys": ["ctrl+m"] }),
        json!({ "keys": ["ctrl+j"] }),
    ] {
        w.refused(args, "approval").await;
    }
    // Recalled from history: only the screen shows it, after the Up.
    w.fake.set(|m| m.screen = "$ git push\n".into());
    let (ok, out) = w.term(json!({ "keys": ["up", "enter"] })).await;
    assert!(!ok && out.contains("already done: press up"), "{out}");
    assert_eq!(w.fake.sent(), ["send-keys -t %0 Up"]);
    // A wrapped line: the word is on the row above the cursor's.
    w.fake.set(|m| {
        m.screen = format!("$ git push {}\nxx\n", "x".repeat(69));
        m.cursor = 1;
    });
    w.refused(json!({ "keys": ["enter"] }), "approval").await;
    w.fake.set(|m| m.screen = "$ pushed\n$ ls\n".into());
    assert!(w.term(json!({ "keys": ["enter"] })).await.0);
}

#[tokio::test(start_paused = true)]
async fn never_types_into_the_terminal_of_the_server_or_its_client() {
    // The server's parent runs in the pane.
    let mut w = world("own");
    w.fake
        .set(|m| m.procs[0] = proc(SERVER_PARENT, 600, DEV_PANE, 600, "agent"));
    w.refused(json!({ "text": "y" }), "own terminal").await;
    w.refused(json!({ "keys": ["enter"] }), "own terminal")
        .await;
    assert!(w.term(json!({})).await.0);
    // Detached from the chain (a new session), but still on the pane's terminal.
    w.fake
        .set(|m| m.procs[0] = proc(SERVER_PARENT, 1, DEV_PANE, 600, "agent"));
    w.refused(json!({ "text": "y" }), "own terminal").await;

    // A socket client in the pane; one that is unknown or gone.
    let mut w = world("own-socket");
    w.fake
        .set(|m| m.procs.push(proc(700, 600, DEV_PANE, 700, "call")));
    w.session.peer = Some(Some(700));
    w.refused(json!({ "text": "y" }), "own terminal").await;
    w.session.peer = Some(None);
    w.refused(json!({ "text": "y" }), "unknown").await;
    w.session.peer = Some(Some(4242));
    w.refused(json!({ "text": "y" }), "can't be read").await;
    w.fake
        .set(|m| m.procs.push(proc(701, 1, DEV_OTHER, 701, "client")));
    w.session.peer = Some(Some(701));
    assert!(w.term(json!({ "text": "y" })).await.0);
}

#[tokio::test(start_paused = true)]
async fn no_typing_at_a_password_prompt() {
    let mut w = world("password");
    w.fake
        .set(|m| m.ttys.get_mut("/dev/pts/2").unwrap().password = true);
    w.refused(json!({ "text": "hunter2", "submit": true }), "password")
        .await;
    w.refused(json!({ "keys": ["enter"] }), "password").await;
    assert!(w.term(json!({ "keys": ["ctrl+c"] })).await.0);
    let (_, review) = w.call("desktop_review", json!({})).await;
    assert!(!review.contains("hunter2"), "{review}");
}

#[tokio::test(start_paused = true)]
async fn no_typing_where_it_would_not_arrive_as_typed() {
    let mut w = world("blocked");
    w.fake
        .set(|m| m.clients = VecDeque::from([client(1, 0, 1)]));
    w.refused(json!({ "text": "x" }), "copy mode").await;
    w.fake
        .set(|m| m.clients = VecDeque::from([client(0, 1, 1)]));
    w.refused(json!({ "text": "x" }), "synchronize-panes").await;
    w.fake.set(|m| {
        m.clients = VecDeque::from([client(0, 0, 1)]);
        m.procs.push(proc(800, 600, DEV_PANE, 800, "tmux: client"));
    });
    w.refused(json!({ "text": "x" }), "runs in this pane").await;
}

#[tokio::test(start_paused = true)]
async fn checks_the_pane_again_before_sending() {
    let mut w = world("recheck");
    let other = client(0, 0, 1).replace("%0", "%1");
    w.fake
        .set(|m| m.clients = VecDeque::from([client(0, 0, 1), other]));
    w.refused(json!({ "text": "x" }), "another pane").await;
}

#[tokio::test(start_paused = true)]
async fn refuses_when_the_pane_is_not_certain() {
    // A second window of the same program.
    let mut w = world("windows");
    w.windows
        .0
        .lock()
        .unwrap()
        .push(win("t2", 500, "other", "9"));
    w.refused(json!({}), "not guessing").await;
    w.refused(json!({ "text": "x" }), "not guessing").await;
    // A second tab.
    let mut w = world("tabs");
    w.fake
        .set(|m| m.procs.push(proc(503, 500, DEV_OTHER, 503, "zsh")));
    w.refused(json!({}), "not guessing").await;
    // Two tmux clients in one window.
    let mut w = world("clients");
    let two = client(0, 0, 1) + &client(0, 0, 1).replace("502 /dev/pts/1", "501 /dev/pts/1");
    w.fake.set(|m| m.clients = VecDeque::from([two]));
    w.refused(json!({}), "not guessing").await;
    // A window with no channel.
    let mut w = world("none");
    w.windows
        .0
        .lock()
        .unwrap()
        .push(win("editor", 42, "x", "9"));
    w.refused(json!({ "window_id": "editor" }), "No terminal channel")
        .await;
    // Only what was turned on.
    w.daemon.set_terminals(Terminals::parse("kitty").unwrap());
    w.refused(json!({}), "No terminal channel").await;
}

fn kitty_window(id: i64, pid: i32, title: &str) -> Value {
    json!({ "id": id, "is_active": true, "pid": pid, "title": title, "columns": 80 })
}

/// Kitty (pid 500) with two OS windows; window 1 runs bash on pts/2.
fn kitty() -> Fake {
    let fake = machine();
    fake.set(|m| {
        m.procs.truncate(2);
        m.procs.extend([
            proc(500, 1, 0, -1, "kitty"),
            proc(600, 500, DEV_PANE, 600, "bash"),
            proc(601, 500, DEV_OTHER, 601, "bash"),
        ]);
        m.clients.clear();
        m.env
            .insert((600, "KITTY_LISTEN_ON".into()), "unix:/k-500".into());
        m.listeners.insert("/k-500".into(), 500);
        m.ttys.insert(
            format!("/dev/pts/{}", rustix::fs::minor(DEV_PANE)),
            Tty {
                dev: DEV_PANE,
                password: false,
            },
        );
        m.kitty_ls = json!([
            { "id": 1, "tabs": [{ "is_active": true, "windows": [kitty_window(3, 600, "one")] }] },
            { "id": 2, "tabs": [{ "is_active": true, "windows": [kitty_window(4, 601, "two")] }] },
        ])
        .to_string();
    });
    fake
}

#[tokio::test(start_paused = true)]
async fn kitty_matches_by_title_and_sends_through_its_socket() {
    let mut w = world_with("kitty", false, kitty());
    w.windows.0.lock().unwrap()[0].title = "one".into();
    let (ok, out) = w.term(json!({ "text": "a\\eb", "keys": ["pageup"] })).await;
    assert!(ok, "{out}");
    assert!(
        out.starts_with("[bash · /home/u/600 · cursor line 3]\n$ echo hi"),
        "{out}"
    );
    assert_eq!(
        w.fake.sent(),
        [
            "@ --to unix:/k-500 --use-password never send-text --match id:3 --stdin <\"a\\\\eb\"",
            "@ --to unix:/k-500 --use-password never send-key --match id:3 page_up",
        ]
    );
    w.refused(json!({ "text": "a\nb" }), "bracketed paste")
        .await;
    w.windows.0.lock().unwrap()[0].title = "neither".into();
    w.refused(json!({}), "not guessing").await;
    // Somebody else's socket in the environment is not used.
    w.fake.set(|m| {
        m.listeners.insert("/k-500".into(), 7);
    });
    w.refused(json!({}), "No terminal channel").await;
}

#[tokio::test(start_paused = true)]
async fn tmux_inside_kitty_goes_through_tmux() {
    let fake = kitty();
    fake.set(|m| {
        // The kitty window on pts/2 runs a tmux client; its pane is on pts/1.
        m.procs.push(proc(602, 600, DEV_PANE, 602, "tmux: client"));
        m.procs.push(proc(700, 599, DEV_CLIENT, 700, "vim"));
        m.clients = VecDeque::from([format!(
            "602 /dev/pts/{} 0 %7 /dev/pts/1 700 80 0 0 0 1 attached\n",
            rustix::fs::minor(DEV_PANE)
        )]);
    });
    let mut w = world_with("kitty-tmux", false, fake);
    w.windows.0.lock().unwrap()[0].title = "one".into();
    let (ok, out) = w.term(json!({ "text": ":q" })).await;
    assert!(ok && out.starts_with("[vim"), "{out}");
    assert_eq!(w.fake.sent(), ["send-keys -t %7 -l -- :q"]);
    // Without tmux turned on, typing through kitty into tmux is refused.
    w.daemon.set_terminals(Terminals::parse("kitty").unwrap());
    w.refused(json!({ "text": "x" }), "runs in this pane").await;
}

#[tokio::test(start_paused = true)]
async fn never_types_into_a_terminal_with_an_agent_in_it() {
    let mut w = world("agent-pane");
    // As when the client's window is only the front end of a background process.
    w.fake
        .set(|m| m.procs.push(proc(800, 600, DEV_PANE, 800, "claude")));
    w.refused(
        json!({ "text": "y", "submit": true }),
        "agent program `claude`",
    )
    .await;
    w.refused(json!({ "keys": ["enter"] }), "permission prompts")
        .await;
}

/// As `wezterm cli list --format json` prints it (WezTerm docs); not installed here.
const WEZTERM_LIST: &str = r#"[
 {"window_id":0,"tab_id":0,"pane_id":0,"workspace":"default","size":{"rows":24,"cols":80},
  "title":"bash","cwd":"file://host/home/u","cursor_x":2,"cursor_y":0,"is_active":true,
  "tab_title":"","window_title":"","tty_name":"/dev/pts/2"},
 {"window_id":0,"tab_id":1,"pane_id":1,"workspace":"default","size":{"rows":24,"cols":80},
  "title":"top","cwd":"file://host/home/u","is_active":true,"window_title":"",
  "tty_name":"/dev/pts/3"}
]"#;

#[tokio::test(start_paused = true)]
async fn wezterm_needs_the_focused_pane_when_there_are_tabs() {
    let fake = machine();
    fake.set(|m| {
        m.procs.truncate(2);
        m.procs.extend([
            proc(500, 1, 0, -1, "wezterm-gui"),
            proc(600, 500, DEV_PANE, 600, "bash"),
        ]);
        m.clients.clear();
        m.env
            .insert((600, "WEZTERM_UNIX_SOCKET".into()), "/w-500".into());
        m.listeners.insert("/w-500".into(), 500);
        m.wezterm_list = WEZTERM_LIST.into();
        m.wezterm_clients = "[]".into();
    });
    let mut w = world_with("wezterm", false, fake);
    w.refused(json!({}), "not guessing").await;
    w.fake
        .set(|m| m.wezterm_clients = r#"[{"focused_pane_id":0}]"#.into());
    assert!(w.term(json!({})).await.0);
    w.fake.set(|m| {
        let mut panes: Vec<Value> = serde_json::from_str(WEZTERM_LIST).unwrap();
        panes.truncate(1);
        m.wezterm_list = Value::Array(panes).to_string();
    });
    let (ok, out) = w.term(json!({ "keys": ["up", "ctrl+d"] })).await;
    assert!(ok && out.starts_with("[bash · /home/u/600]"), "{out}");
    assert_eq!(
        w.fake.sent(),
        [
            "cli --no-auto-start send-text --pane-id 0 --no-paste <\"\\u{1b}[A\"",
            "cli --no-auto-start send-text --pane-id 0 --no-paste <\"\\u{4}\"",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn listed_only_when_turned_on() {
    let mut w = world("off");
    let list = async |w: &mut World| {
        w.session
            .handle_request(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
            .await
            .unwrap()["result"]["tools"]
            .to_string()
    };
    assert!(list(&mut w).await.contains("desktop_terminal"));
    w.daemon.set_terminals(Terminals::default());
    assert!(!list(&mut w).await.contains("desktop_terminal"));
    w.refused(json!({}), "is off").await;
    assert!(Terminals::parse("tmux, konsole").is_err());
    let def = tool_definition();
    assert!(def["description"].as_str().unwrap().len() <= 100);
    assert!(def.to_string().len() < 600, "{}", def.to_string().len());
}

#[tokio::test(start_paused = true)]
async fn a_step_of_a_batch_and_of_a_lane() {
    let mut w = world("batch");
    let step = json!({ "tool": "desktop_terminal", "args": { "window_id": "t", "text": "ls" } });
    let (ok, out) = w.call("desktop_batch", json!({ "actions": [step] })).await;
    assert!(ok && out.contains("$ echo hi\nhi"), "{out}");

    w.windows.0.lock().unwrap().push(win("u", 42, "x", "9"));
    let lanes = json!({ "lanes": [
        { "window_id": "t", "actions": [{ "tool": "desktop_terminal", "args": { "text": "pwd" } }] },
        { "window_id": "u", "actions": [{ "tool": "desktop_wait", "args": { "ms": 1 } }] },
    ] });
    let (ok, out) = w.call("desktop_batch", lanes).await;
    assert!(ok && out.contains("$ echo hi\nhi"), "{out}");
    assert_eq!(
        w.fake.sent(),
        ["send-keys -t %0 -l -- ls", "send-keys -t %0 -l -- pwd"]
    );
    let other = json!({ "lanes": [
        { "window_id": "t", "actions": [{ "tool": "desktop_terminal", "args": { "window_id": "u" } }] },
        { "window_id": "u", "actions": [{ "tool": "desktop_wait", "args": { "ms": 1 } }] },
    ] });
    let (ok, out) = w.call("desktop_batch", other).await;
    assert!(!ok && out.contains("its own window"), "{out}");
}

#[test]
fn reads_stat_and_escape_sequences() {
    let p = parse_stat(7, "7 (tmux: client) S 1 7 7 34817 7 0 0").unwrap();
    assert_eq!((p.ppid, p.tpgid, p.comm.as_str()), (1, 7, "tmux: client"));
    assert_eq!(p.tty, rustix::fs::makedev(136, 1));
    assert_eq!(parse_stat(7, "7 (a) b) S 3 7 7 0 -1 0").unwrap().tty, 0);
    assert_eq!(
        strip_escapes("a\x1b[1mb\x1b]8;;x\x07\n\x1b[?25h\x1b[2;9H\x1b[5 q"),
        ("ab\n".to_string(), Some(1))
    );
}

#[tokio::test(start_paused = true)]
async fn interrupted_submit_cannot_join_the_next_command() {
    let mut w = world("partial-submit");
    let original = client(0, 0, 1);
    let other = original.replace("%0", "%1");
    w.fake
        .set(|m| m.clients = VecDeque::from([original.clone(), original.clone(), other]));
    let (ok, report) = w.term(json!({"text":"echo partial","submit":true})).await;
    assert!(!ok && report.contains("another pane"), "{report}");
    assert_eq!(w.fake.sent().len(), 1);
    w.fake.set(|m| m.clients = VecDeque::from([original]));
    assert!(w.term(json!({})).await.0);
    w.refused(
        json!({"text":"echo next","submit":true}),
        "unfinished input",
    )
    .await;
    w.refused(json!({"submit":true}), "unfinished input").await;
    assert!(w.term(json!({"keys":["ctrl+c"]})).await.0);
    assert!(w.term(json!({"text":"echo next","submit":true})).await.0);
}
