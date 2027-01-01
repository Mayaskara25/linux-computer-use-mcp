//! Background actions at the same time (`input_access`) and `desktop_batch` lanes. The clock is
//! paused, so elapsed times are exact.

use std::sync::Mutex;

use async_trait::async_trait;
use tokio::time::{Instant, sleep};

use super::*;
use crate::session_lock::{LockState, StaticLockProbe};

/// Windows the tests change while calls run.
#[derive(Clone, Default)]
struct Desk {
    windows: Arc<Mutex<Vec<WindowInfo>>>,
    /// `focus <id>` / `move <id> <workspace>`.
    log: Arc<Mutex<Vec<String>>>,
    /// The workspaces on screen; unknown when `None`.
    visible: Arc<Mutex<Option<Vec<String>>>>,
}

impl Desk {
    fn focus(&self, id: &str) {
        for w in self.windows.lock().unwrap().iter_mut() {
            w.focused = w.id == id;
        }
    }

    fn change(&self, id: &str, f: impl FnOnce(&mut WindowInfo)) {
        f(self
            .windows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|w| w.id == id)
            .unwrap());
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait]
impl CompositorBackend for Desk {
    fn name(&self) -> &'static str {
        "desk"
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.windows.lock().unwrap().clone())
    }
    async fn focus_window(&self, id: &str) -> Result<()> {
        self.log.lock().unwrap().push(format!("focus {id}"));
        self.focus(id);
        Ok(())
    }
    async fn move_window_to_workspace(&self, id: &str, ws: &str) -> Result<bool> {
        self.log.lock().unwrap().push(format!("move {id} {ws}"));
        self.change(id, |w| w.workspace = ws.to_string());
        Ok(true)
    }
    async fn set_window_geometry(
        &self,
        id: &str,
        position: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
    ) -> Result<Option<String>> {
        self.log
            .lock()
            .unwrap()
            .push(format!("geometry {id} {position:?} {size:?}"));
        self.change(id, |w| {
            if let Some((x, y)) = position {
                (w.rect.x, w.rect.y) = (x, y);
            }
            // Like an app with a minimum size.
            if let Some((width, height)) = size {
                (w.rect.width, w.rect.height) = (width.max(200), height.max(150));
            }
        });
        Ok(None)
    }
    async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
        Ok(RgbImage::new(4, 4))
    }
    async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
        Ok(self.visible.lock().unwrap().clone())
    }
    async fn desktop_bounds(&self) -> Result<Rect> {
        Ok(Rect::new(0, 0, 1920, 1080))
    }
}

fn win(id: &str, pid: i32, ws: &str) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        class: format!("app-{id}"),
        title: format!("title-{id}"),
        workspace: ws.into(),
        rect: Rect::new(0, 0, 800, 600),
        focused: false,
        pid: (pid > 0).then_some(pid),
    }
}

fn el(id: &str, role: &str, name: &str, path: &str) -> UiElement {
    UiElement {
        id: id.into(),
        bus: ":1.1".into(),
        path: path.into(),
        role: role.into(),
        name: name.into(),
        rect: Rect::new(10, 10, 80, 24),
        enabled: true,
        ..Default::default()
    }
}

fn elements() -> ElementMap {
    ElementMap::from_elements(vec![
        el("e1", "push button", "Go", "/go"),
        el("e2", "push button", "Plain", "/plain"),
        el("e3", "entry", "Name", "/entry"),
        el("e4", "password text", "Secret", "/pw"),
    ])
}

struct World {
    desk: Desk,
    daemon: Arc<SharedDaemon>,
    dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The user in `u` (workspace 1); agent apps `a`, `a2` (one process), `b` and `c` on workspace 9.
fn world(tag: &str) -> World {
    let desk = Desk::default();
    *desk.windows.lock().unwrap() = vec![
        win("u", 1, "1"),
        win("a", 10, "9"),
        win("a2", 10, "9"),
        win("b", 20, "9"),
        win("c", 30, "9"),
    ];
    desk.focus("u");
    let dir = std::env::temp_dir().join(format!("ldm-par-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = SharedDaemon::with_state_dir(Box::new(desk.clone()), false, dir.clone());
    daemon.set_fake_walks(vec![elements()]);
    let mut fake = FakeAtspi::default();
    fake.nodes.insert(
        "/go".into(),
        FakeAtspiNode {
            actions: vec!["click".into()],
            action_succeeds: true,
            ..Default::default()
        },
    );
    for path in ["/entry", "/pw"] {
        fake.nodes.insert(
            path.into(),
            FakeAtspiNode {
                grab_focus: true,
                editable: true,
                ..Default::default()
            },
        );
    }
    daemon.set_fake_atspi(fake);
    daemon.set_fake_uinput(FakeUinput::default());
    World { desk, daemon, dir }
}

impl World {
    /// A session that has just seen window `id`.
    fn session(&self, id: &str) -> ClientSession {
        let mut s = ClientSession::new(Arc::clone(&self.daemon), id);
        let mut map = elements();
        s.ids.assign(&mut map);
        s.elements = map;
        s.window_key = Some(id.into());
        s.shown_ids = ["e1", "e2", "e3", "e4"].map(String::from).into();
        s
    }

    fn stop(&self) {
        activity::engage_stop(&self.dir).unwrap();
    }
}

async fn call(s: &mut ClientSession, name: &str, args: Value) -> (bool, String) {
    let r = s
        .handle_request(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .await
        .unwrap()["result"]
        .clone();
    let text = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    (r["isError"] != true, text)
}

fn press(id: &str, settle: u64) -> Value {
    json!({ "element_id": id, "pointer": false, "action_settle_ms": settle, "observe": "none" })
}

/// Left to the server: background first, then real input. The fixed settle keeps the real
/// accessibility bus out of it: with a paused clock, waiting for it would run into every timeout.
fn auto_press(id: &str) -> Value {
    json!({ "element_id": id, "action_settle_ms": 0, "observe": "none" })
}

async fn after<T>(ms: u64, f: impl Future<Output = T>) -> T {
    sleep(Duration::from_millis(ms)).await;
    f.await
}

#[tokio::test(start_paused = true)]
async fn different_apps_overlap_and_the_same_app_takes_turns() {
    let w = world("overlap");
    for (first, second, expected) in [("a", "b", 300), ("a", "a", 600), ("a", "a2", 600)] {
        let (mut x, mut y) = (w.session(first), w.session(second));
        let t = Instant::now();
        let (r1, r2) = tokio::join!(
            call(&mut x, "desktop_press", press("e1", 300)),
            call(&mut y, "desktop_press", press("e1", 300)),
        );
        assert!(r1.0 && r2.0, "{r1:?} {r2:?}");
        assert_eq!(t.elapsed().as_millis(), expected, "{first} and {second}");
    }
}

#[tokio::test(start_paused = true)]
async fn unknown_processes_take_turns_per_window() {
    let w = world("no-pid");
    for id in ["a", "a2"] {
        w.desk.change(id, |w| w.pid = None);
    }
    for (second, expected) in [("a2", 300), ("a", 600)] {
        let (mut x, mut y) = (w.session("a"), w.session(second));
        let t = Instant::now();
        tokio::join!(
            call(&mut x, "desktop_press", press("e1", 300)),
            call(&mut y, "desktop_press", press("e1", 300)),
        );
        assert_eq!(t.elapsed().as_millis(), expected, "{second}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_element_of_no_known_window_runs_alone() {
    let w = world("all-windows");
    let (mut x, mut y) = (w.session("a"), w.session("b"));
    x.window_key = Some("all".into());
    let t = Instant::now();
    tokio::join!(
        call(&mut x, "desktop_press", press("e1", 300)),
        call(&mut y, "desktop_press", press("e1", 300)),
    );
    assert_eq!(t.elapsed().as_millis(), 600);
}

#[tokio::test(start_paused = true)]
async fn real_input_waits_for_background_and_goes_before_later_background() {
    let w = world("exclusive");
    let t = Instant::now();
    let clicked: Arc<Mutex<Vec<(u128, usize)>>> = Arc::default();
    let (seen, daemon) = (Arc::clone(&clicked), Arc::downgrade(&w.daemon));
    w.daemon.set_fake_uinput(FakeUinput {
        on_action: Some(Box::new(move |_| {
            let actions = daemon.upgrade().unwrap().fake_atspi_log().len();
            seen.lock()
                .unwrap()
                .push((t.elapsed().as_millis(), actions));
        })),
        ..Default::default()
    });
    let (mut a, mut b, mut real) = (w.session("a"), w.session("b"), w.session("u"));
    let (ra, rr, rb) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 300)),
        after(
            50,
            call(
                &mut real,
                "desktop_press",
                json!({ "x": 50, "y": 50, "settle_ms": 200 })
            )
        ),
        // Another app, but real input is already waiting.
        after(100, async {
            let r = call(&mut b, "desktop_press", press("e1", 0)).await;
            (r, t.elapsed().as_millis())
        }),
    );
    assert!(ra.0 && rr.0 && rb.0.0, "{ra:?} {rr:?} {rb:?}");
    assert_eq!(*clicked.lock().unwrap(), [(300, 1)]);
    assert!(rb.1 >= 500, "ran during the click's call, at {}", rb.1);
}

#[tokio::test(start_paused = true)]
async fn two_calls_falling_back_to_real_input_do_not_deadlock() {
    let w = world("escalate");
    let (mut a, mut b, mut c) = (w.session("a"), w.session("b"), w.session("c"));
    let done = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            call(&mut a, "desktop_press", auto_press("e2")),
            call(&mut b, "desktop_press", auto_press("e2")),
            call(&mut c, "desktop_press", press("e1", 300)),
        )
    })
    .await
    .expect("deadlock");
    assert!(done.0.0 && done.1.0 && done.2.0, "{done:?}");
    assert!(done.0.1.contains("Clicked"), "{}", done.0.1);
    let clicks = w.daemon.fake_uinput_log();
    assert_eq!(clicks.len(), 2, "{clicks:?}");
}

/// An auto press on `b` that has to wait for `a`'s background action before its click, with
/// `change` happening in between.
async fn fall_back_after(w: &World, change: impl FnOnce()) -> (bool, String) {
    let (mut a, mut b) = (w.session("a"), w.session("b"));
    let (_, r, ()) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 300)),
        after(10, call(&mut b, "desktop_press", auto_press("e2"))),
        after(100, async { change() }),
    );
    r
}

#[tokio::test(start_paused = true)]
async fn guards_are_checked_again_before_falling_back_to_real_input() {
    let w = world("reguard-none");
    let r = fall_back_after(&w, || {}).await;
    assert!(r.0, "{r:?}");
    assert_eq!(w.daemon.fake_uinput_log().len(), 1);

    let w = world("reguard-stop");
    let r = fall_back_after(&w, || w.stop()).await;
    assert!(!r.0 && r.1.contains("panic stop"), "{r:?}");
    assert!(w.daemon.fake_uinput_log().is_empty());
    assert!(w.desk.log().is_empty(), "{:?}", w.desk.log());

    let w = world("reguard-lock");
    let r = fall_back_after(&w, || {
        w.daemon.set_lock_guard(SessionLockGuard::with_probe(
            Arc::new(StaticLockProbe(LockState::Locked)),
            Duration::ZERO,
        ));
    })
    .await;
    assert!(!r.0 && r.1.contains("session is locked"), "{r:?}");
    assert!(w.daemon.fake_uinput_log().is_empty() && w.desk.log().is_empty());

    let w = world("reguard-workspace");
    w.daemon.set_allowed_workspaces(vec!["9".into()]);
    let r = fall_back_after(&w, || w.desk.change("b", |x| x.workspace = "1".into())).await;
    assert!(!r.0 && r.1.contains("allowed: 9"), "{r:?}");
    assert!(w.daemon.fake_uinput_log().is_empty() && w.desk.log().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_screen_request_made_meanwhile_blocks_the_fallback() {
    let w = world("reguard-pending");
    let (mut a, mut b, mut c) = (w.session("a"), w.session("b"), w.session("c"));
    let (_, r, asked) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 300)),
        after(10, call(&mut b, "desktop_press", auto_press("e2"))),
        after(
            100,
            call(
                &mut c,
                "desktop_request_screen",
                json!({
                    "window_id": "c", "reason": "one click",
                    "steps": [{ "tool": "desktop_press", "args": { "x": 5, "y": 5 } }]
                })
            )
        ),
    );
    assert!(asked.0, "{asked:?}");
    assert!(!r.0 && r.1.contains("a screen request is waiting"), "{r:?}");
    assert!(w.daemon.fake_uinput_log().is_empty() && w.desk.log().is_empty());
}

#[tokio::test(start_paused = true)]
async fn background_calls_check_the_stop_after_waiting_for_their_turn() {
    let w = world("stop-turn");
    let (mut a, mut a2) = (w.session("a"), w.session("a2"));
    let (_, r, ()) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 300)),
        after(10, call(&mut a2, "desktop_press", press("e1", 0))),
        after(100, async { w.stop() }),
    );
    assert!(!r.0 && r.1.contains("panic stop"), "{r:?}");
    assert_eq!(w.daemon.fake_atspi_log().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_window_opened_while_waiting_for_real_input_is_not_moved() {
    let w = world("rehome-wait");
    let r = fall_back_after(&w, || {
        w.desk.windows.lock().unwrap().push(win("b-new", 20, "1"));
    })
    .await;
    assert!(r.0, "{r:?}");
    assert!(
        !w.desk.log().iter().any(|l| l.starts_with("move")),
        "{:?}",
        w.desk.log()
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_actions_move_only_their_own_popups() {
    let w = world("popups");
    let (mut a, mut b) = (w.session("a"), w.session("b"));
    w.desk.change("b", |x| x.workspace = "8".into());
    let (ra, rb, ()) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 300)),
        call(&mut b, "desktop_press", press("e1", 300)),
        after(100, async {
            let mut ws = w.desk.windows.lock().unwrap();
            ws.push(win("a-popup", 10, "1"));
            ws.push(win("b-popup", 20, "1"));
        }),
    );
    let mut log = w.desk.log();
    log.sort();
    assert_eq!(log, ["move a-popup 9", "move b-popup 8"]);
    assert!(ra.1.contains("app-a-popup") && !ra.1.contains("b-popup"));
    assert!(rb.1.contains("app-b-popup") && !rb.1.contains("a-popup"));
}

#[tokio::test(start_paused = true)]
async fn a_focus_change_is_given_back_by_the_action_whose_app_made_it() {
    let w = world("theft");
    let (mut a, mut b) = (w.session("a"), w.session("b"));
    // `b` ends first, while `a`'s app (on the same workspace) has the focus.
    let (ra, rb, ()) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 400)),
        call(&mut b, "desktop_press", press("e1", 200)),
        after(100, async { w.desk.focus("a") }),
    );
    assert!(!rb.1.contains("took focus"), "{}", rb.1);
    assert!(ra.1.contains("gave it back to `app-u`"), "{}", ra.1);
    assert_eq!(w.desk.log(), ["focus u"]);
}

#[tokio::test(start_paused = true)]
async fn an_action_started_during_anothers_focus_grab_still_finds_the_user() {
    let w = world("theft-late");
    w.desk.change("b", |x| x.workspace = "8".into());
    let (mut a, mut b) = (w.session("a"), w.session("b"));
    let (_, rb, (), ()) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 400)),
        after(150, call(&mut b, "desktop_press", press("e1", 400))),
        after(100, async { w.desk.focus("a") }),
        after(450, async { w.desk.focus("b") }),
    );
    // Back to the user, not to `a`, which only had the focus when `b`'s action began.
    assert!(rb.1.contains("gave it back to `app-u`"), "{}", rb.1);
    assert_eq!(w.desk.log(), ["focus u", "focus u"]);
}

fn lane(window: &str, actions: Value) -> Value {
    json!({ "window_id": window, "actions": actions })
}

fn go(settle: u64) -> Value {
    json!({ "tool": "desktop_press", "args": { "target": { "name": "Go" }, "action_settle_ms": settle } })
}

fn lanes(l: &[Value]) -> Value {
    json!({ "lanes": l, "observe": "none", "step_delay_ms": 0 })
}

#[tokio::test(start_paused = true)]
async fn lanes_run_at_the_same_time_and_report_one_by_one() {
    let w = world("lanes");
    let mut s = w.session("a");
    let t = Instant::now();
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[
            lane("a", json!([go(300), { "tool": "desktop_type", "args": { "element_id": "e3", "text": "hi", "action_settle_ms": 100 } }])),
            lane("app-b", json!([go(400)])),
        ]),
    )
    .await;
    assert!(ok, "{text}");
    assert_eq!(t.elapsed().as_millis(), 400);
    let (first, second) = text.split_once("lane 2 [b] app-b: ok\n1. ").expect(&text);
    assert!(first.starts_with("lane 1 [a] app-a: ok\n1. desktop_press: Activated `Go`"));
    assert!(
        first.contains("\n2. desktop_type: Inserted 2 chars"),
        "{first}"
    );
    assert!(second.starts_with("desktop_press: Activated `Go`"));

    // Two lanes of one app take turns.
    let t = Instant::now();
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[lane("a", json!([go(300)])), lane("a2", json!([go(300)]))]),
    )
    .await;
    assert!(ok, "{text}");
    assert_eq!(t.elapsed().as_millis(), 600);

    // All of it is in the caller's review, in the order it started.
    let (_, review) = call(&mut s, "desktop_review", json!({})).await;
    assert!(review.starts_with("5 action(s)"), "{review}");
    assert!(review.contains("#1 lane 1: press btn \"Go\""), "{review}");
    assert!(review.contains("#2 lane 2: press btn \"Go\""), "{review}");
    assert!(review.contains("#3 lane 1: type \"hi\""), "{review}");
}

#[tokio::test(start_paused = true)]
async fn lanes_are_checked_before_anything_runs() {
    let w = world("lanes-check");
    let mut s = w.session("a");
    let ok_lane = lane("b", json!([go(0)]));
    let step = |tool: &str, args: Value| lane("a", json!([{ "tool": tool, "args": args }]));
    let many = |n: usize| Value::Array((0..n).map(|_| go(0)).collect());
    let go_target = json!({ "name": "Go" });
    for (bad, why) in [
        (
            step(
                "desktop_press",
                json!({ "target": go_target, "pointer": true }),
            ),
            "background only",
        ),
        (
            step("desktop_press", json!({ "x": 5, "y": 5 })),
            "needs an `element_id` or `target`",
        ),
        (
            step("desktop_focus", json!({ "window_id": "a" })),
            "needs an `element_id` or `target`",
        ),
        (
            step("desktop_hotkey", json!({ "keys": ["enter"] })),
            "not available in lanes",
        ),
        (step("desktop_batch", json!({})), "not available in lanes"),
        (
            step("desktop_press", json!({ "element_id": "e99" })),
            "Unknown element: `e99`",
        ),
        (
            step(
                "desktop_press",
                json!({ "target": { "name": "Go", "window": "c" } }),
            ),
            "not of the lane's app",
        ),
        (
            step("desktop_type", json!({ "target": { "name": "Name" } })),
            "`text`",
        ),
        (
            lane(
                "c",
                json!([{ "tool": "desktop_press", "args": { "element_id": "e1" } }]),
            ),
            "Unknown element: `e1`",
        ),
        (lane("nope", json!([go(0)])), "No mapped window"),
        (lane("all", json!([go(0)])), "window_id"),
        (lane("a", json!([])), "1-100"),
        (lane("a", many(101)), "1-100"),
        (
            lane(
                "a",
                json!([{ "tool": "desktop_wait", "expect": { "state": "nope" } }]),
            ),
            "invalid `expect`",
        ),
    ] {
        let (ok, text) = call(
            &mut s,
            "desktop_batch",
            lanes(&[ok_lane.clone(), bad.clone()]),
        )
        .await;
        assert!(!ok && text.contains(why), "{bad}: {text}");
    }
    for (args, why) in [
        (lanes(std::slice::from_ref(&ok_lane)), "2-6"),
        (lanes(&vec![ok_lane.clone(); 7]), "2-6"),
        (lanes(&vec![lane("a", many(34)); 3]), "at most 100"),
        (
            json!({ "lanes": [ok_lane, ok_lane], "actions": [go(0)] }),
            "not both",
        ),
        (json!({}), "Missing required array `actions`"),
    ] {
        let (ok, text) = call(&mut s, "desktop_batch", args).await;
        assert!(!ok && text.contains(why), "{text}");
    }
    assert!(w.daemon.fake_atspi_log().is_empty());
    // An ID never shown is refused as well.
    s.shown_ids.remove("e1");
    let guessed = step("desktop_press", json!({ "element_id": "e1" }));
    let (ok, text) = call(&mut s, "desktop_batch", lanes(&[guessed, ok_lane])).await;
    assert!(!ok && text.contains("never shown"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn lanes_keep_every_guard() {
    let w = world("lanes-guards");
    let two = lanes(&[lane("a", json!([go(0)])), lane("b", json!([go(0)]))]);
    let mut s = w.session("a");

    w.daemon.set_allowed_workspaces(vec!["1".into()]);
    let (ok, text) = call(&mut s, "desktop_batch", two.clone()).await;
    assert!(
        !ok && text.starts_with("Input blocked: target window"),
        "{text}"
    );
    w.daemon.set_allowed_workspaces(Vec::new());

    w.daemon.set_confirm_before("go");
    let (ok, text) = call(&mut s, "desktop_batch", two.clone()).await;
    assert!(!ok && text.contains("needs the user's approval"), "{text}");
    w.daemon.set_confirm_before("");

    let secret = json!([{ "tool": "desktop_type", "args": { "element_id": "e4", "text": "x" } }]);
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[
            lane("a", secret),
            lane(
                "b",
                json!([{ "tool": "desktop_wait", "args": { "ms": 1 } }]),
            ),
        ]),
    )
    .await;
    assert!(!ok && text.contains("password field"), "{text}");

    w.stop();
    let (ok, text) = call(&mut s, "desktop_batch", two.clone()).await;
    assert!(
        !ok && text.starts_with("Input blocked: panic stop"),
        "{text}"
    );
    assert!(w.daemon.fake_atspi_log().is_empty());

    let dir = w.dir.join("ro");
    let daemon = SharedDaemon::with_state_dir(Box::new(w.desk.clone()), true, dir);
    let mut ro = ClientSession::new(daemon, "ro");
    let (ok, text) = call(&mut ro, "desktop_batch", two).await;
    assert!(!ok && text.starts_with("Read-only mode"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_failing_lane_stops_only_itself() {
    let w = world("lanes-fail");
    let mut s = w.session("a");
    let plain = json!({ "tool": "desktop_press", "args": { "target": { "name": "Plain" } } });
    let two = |stop: bool| {
        let mut a = lanes(&[
            lane("a", json!([plain, go(0)])),
            lane("b", json!([go(100), go(100)])),
        ]);
        a["stop_on_error"] = json!(stop);
        a
    };
    let (ok, text) = call(&mut s, "desktop_batch", two(true)).await;
    assert!(
        !ok && text.starts_with("1 of 2 lanes failed\nlane 1 [a] app-a: FAILED"),
        "{text}"
    );
    assert!(text.contains("lane stopped at action 1 (`desktop_press`): pointer:false refused"));
    assert!(text.contains("lane 2 [b] app-b: ok"), "{text}");
    assert_eq!(w.daemon.fake_atspi_log().len(), 2, "lane 2's steps only");

    let (ok, _) = call(&mut s, "desktop_batch", two(false)).await;
    assert!(!ok);
    assert_eq!(w.daemon.fake_atspi_log().len(), 5, "lane 1 went on");
}

#[tokio::test(start_paused = true)]
async fn the_panic_stop_ends_every_lane_before_its_next_step() {
    let w = world("lanes-stop");
    let mut s = w.session("a");
    let mut args = lanes(&[
        lane("a", json!([go(200), go(0)])),
        // A read-only next step does not run either, whatever `stop_on_error` says.
        lane(
            "b",
            json!([go(200), { "tool": "desktop_wait", "args": { "ms": 5000 } }, go(0)]),
        ),
    ]);
    args["stop_on_error"] = json!(false);
    let t = Instant::now();
    let ((ok, text), ()) = tokio::join!(
        call(&mut s, "desktop_batch", args),
        after(100, async { w.stop() }),
    );
    assert!(!ok && text.starts_with("2 of 2 lanes failed"), "{text}");
    assert_eq!(
        text.matches("lane stopped at action 2").count(),
        2,
        "{text}"
    );
    assert_eq!(t.elapsed().as_millis(), 200);
    assert_eq!(w.daemon.fake_atspi_log().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_call_leaves_no_lane_running() {
    let w = world("lanes-drop");
    let mut s = w.session("a");
    let args = lanes(&[
        lane("a", json!([go(200), go(0)])),
        lane("b", json!([go(200), go(0)])),
    ]);
    let _ = tokio::time::timeout(
        Duration::from_millis(100),
        call(&mut s, "desktop_batch", args),
    )
    .await
    .expect_err("still running");
    sleep(Duration::from_secs(5)).await;
    assert_eq!(w.daemon.fake_atspi_log().len(), 2);
    assert!(w.daemon.input_lock.try_write().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_client_that_left_ends_lanes_and_batches_but_a_half_closed_one_does_not() {
    use std::os::unix::net::UnixStream;
    let steps = json!([go(200), go(0)]);
    let both = lanes(&[lane("a", steps.clone()), lane("b", steps.clone())]);
    for (args, all, first) in [(both, 4, 2), (json!({ "actions": steps }), 2, 1)] {
        for (leaves, expected) in [(false, all), (true, first)] {
            let w = world("client-gone");
            let mut s = w.session("a");
            let (ours, theirs) = UnixStream::pair().unwrap();
            s.client = Some(Arc::new(ours.into()));
            theirs.shutdown(std::net::Shutdown::Write).unwrap();
            let mut theirs = Some(theirs);
            let mut args = args.clone();
            args["observe"] = json!("none");
            let _ = tokio::join!(call(&mut s, "desktop_batch", args), async {
                sleep(Duration::from_millis(100)).await;
                if leaves {
                    theirs.take();
                }
            });
            assert_eq!(
                w.daemon.fake_atspi_log().len(),
                expected,
                "leaves: {leaves}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn real_input_gets_in_between_lane_steps() {
    let w = world("lanes-real");
    let (mut s, mut real) = (w.session("a"), w.session("u"));
    let steps = || json!([go(100), go(100), go(100), go(100)]);
    let t = Instant::now();
    let (r, at) = tokio::join!(
        call(
            &mut s,
            "desktop_batch",
            lanes(&[lane("a", steps()), lane("b", steps())])
        ),
        after(50, async {
            call(
                &mut real,
                "desktop_press",
                json!({ "x": 5, "y": 5, "observe": "none" }),
            )
            .await;
            t.elapsed().as_millis()
        }),
    );
    assert!(r.0, "{}", r.1);
    assert_eq!(at, 100);
}

#[tokio::test(start_paused = true)]
async fn element_ids_stay_the_callers_after_lanes() {
    let w = world("lanes-ids");
    let mut s = w.session("a");
    let mut args = lanes(&[
        // Looks at another window in between: the next ID is still the caller's.
        lane(
            "a",
            json!([
                { "tool": "desktop_wait_for", "args": { "target": { "name": "Go", "window": "c" } } },
                { "tool": "desktop_press", "args": { "element_id": "e1", "action_settle_ms": 0 } }
            ]),
        ),
        lane("b", json!([go(0)])),
    ]);
    args["observe"] = json!("diff");
    let (ok, text) = call(&mut s, "desktop_batch", args).await;
    assert!(ok, "{text}");
    let (a, b) = text.split_once("lane 2").unwrap();
    assert!(a.contains("e1 btn Go"), "{a}");
    assert!(b.contains("btn Go") && !b.contains("e1 btn"), "{b}");
    assert!(b.contains("IDs left out"), "{b}");
    assert_eq!(s.window_key.as_deref(), Some("a"));
    let (ok, text) = call(&mut s, "desktop_press", press("e1", 0)).await;
    assert!(ok && text.contains("`Go`"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_search_after_lanes_reads_the_window_again() {
    let w = world("lanes-search");
    let mut s = w.session("a");
    let query = json!({ "query": "go", "window_id": "a" });
    let (ok, text) = call(&mut s, "desktop_snapshot", query.clone()).await;
    assert!(ok, "{text}");
    let (_, text) = call(&mut s, "desktop_snapshot", query.clone()).await;
    assert!(!text.contains("came after"), "{text}");
    let both = lanes(&[lane("a", json!([go(0)])), lane("b", json!([go(0)]))]);
    let (ok, text) = call(&mut s, "desktop_batch", both).await;
    assert!(ok, "{text}");
    let (ok, text) = call(&mut s, "desktop_snapshot", query).await;
    assert!(ok && text.contains("input or a wait came after"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_handover_started_meanwhile_blocks_the_fallback_and_keeps_its_focus() {
    let w = world("reguard-handover");
    let (mut a, mut b, mut c) = (w.session("a"), w.session("b"), w.session("c"));
    let (ra, rb, ()) = tokio::join!(
        call(&mut a, "desktop_press", press("e1", 600)),
        after(10, call(&mut b, "desktop_press", auto_press("e2"))),
        after(100, async {
            // The handed-over window is on the workspace `a` works on.
            let (ok, text) = call(
                &mut c,
                "desktop_request_screen",
                json!({ "mode": "handover", "window_id": "c", "reason": "edit", "estimate_s": 60 }),
            )
            .await;
            assert!(ok, "{text}");
            let request: Value = serde_json::from_str(&text).unwrap();
            let id = request["request_id"].as_str().unwrap();
            w.daemon
                .screen_requests
                .decide_action(&w.daemon, id, "handover")
                .unwrap();
        }),
    );
    assert!(
        !rb.0 && rb.1.contains(screen_request::HANDOVER_OTHER_SESSION_BLOCK),
        "{rb:?}"
    );
    assert!(w.daemon.fake_uinput_log().is_empty());
    assert!(ra.0 && !ra.1.contains("took focus"), "{ra:?}");
    assert_eq!(w.desk.log(), ["focus c"]);
}

fn moved_elements(dx: i32) -> ElementMap {
    let mut els = elements().elements().to_vec();
    els.iter_mut().for_each(|e| e.rect.x += dx);
    ElementMap::from_elements(els)
}

/// A session that snapshotted window `a`, with the window's place remembered.
fn snapshotted(w: &World) -> ClientSession {
    let mut s = w.session("a");
    s.elements
        .set_read_at(vec![("a".into(), Rect::new(0, 0, 800, 600))]);
    s
}

fn place(id: &str, x: i32) -> Value {
    json!({ "window_id": id, "x": x })
}

#[tokio::test(start_paused = true)]
async fn moves_a_window_without_focus_or_input_and_reports_its_real_rect() {
    let w = world("window-move");
    let mut s = w.session("a");
    let (ok, text) = call(&mut s, "desktop_window", place("a", 300)).await;
    assert!(ok, "{text}");
    assert_eq!(
        text,
        "Window `app-a` (a) is now at x=300 y=0 width=800 height=600"
    );
    assert_eq!(w.desk.log(), ["geometry a Some((300, 0)) None"]);
    assert!(w.daemon.fake_uinput_log().is_empty());
    let (ok, text) = call(
        &mut s,
        "desktop_window",
        json!({ "window_id": "a", "width": 100, "height": 100 }),
    )
    .await;
    assert!(
        ok && text.contains("width=200 height=150; NOT what was asked"),
        "{text}"
    );
    let (ok, text) = call(&mut s, "desktop_review", json!({})).await;
    assert!(
        ok && text.contains("move/resize window \"a\" to x=300"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn moving_a_window_keeps_every_guard() {
    let w = world("window-guards");
    let mut s = w.session("a");
    w.desk.change("b", |x| x.class = "linux-desktop-mcp".into());
    for (args, why) in [
        (json!({ "window_id": "a" }), "at least one"),
        (json!({ "x": 1 }), "Missing required string `window_id`"),
        (json!({ "window_id": "app-a", "x": 1 }), "matches 2 windows"),
        (place("zz", 1), "No mapped window"),
        (place("linux-desktop-mcp", 1), "own window"),
        (place("a", 1900), "less than 50 px"),
    ] {
        let (ok, text) = call(&mut s, "desktop_window", args).await;
        assert!(!ok && text.contains(why), "{why}: {text}");
    }
    w.daemon.set_allowed_workspaces(vec!["1".into()]);
    let (ok, text) = call(&mut s, "desktop_window", place("a", 1)).await;
    assert!(!ok && text.contains("allowed: 1"), "{text}");
    w.daemon.set_allowed_workspaces(Vec::new());
    w.daemon.set_lock_guard(SessionLockGuard::with_probe(
        Arc::new(StaticLockProbe(LockState::Locked)),
        Duration::ZERO,
    ));
    let (ok, text) = call(&mut s, "desktop_window", place("a", 1)).await;
    assert!(!ok && text.contains("session is locked"), "{text}");
    w.stop();
    let (ok, text) = call(&mut s, "desktop_window", place("a", 1)).await;
    assert!(!ok && text.contains("panic stop"), "{text}");
    let daemon = SharedDaemon::with_state_dir(Box::new(w.desk.clone()), true, w.dir.join("ro"));
    let mut ro = ClientSession::new(daemon, "ro");
    let (ok, text) = call(&mut ro, "desktop_window", place("a", 1)).await;
    assert!(!ok && text.starts_with("Read-only mode"), "{text}");
    assert!(w.desk.log().is_empty(), "{:?}", w.desk.log());
}

#[tokio::test(start_paused = true)]
async fn a_handover_allows_only_its_own_window_to_be_moved() {
    let w = world("window-handover");
    let (mut c, mut other) = (w.session("c"), w.session("b"));
    let (ok, text) = call(
        &mut c,
        "desktop_request_screen",
        json!({ "mode": "handover", "window_id": "c", "reason": "edit", "estimate_s": 60 }),
    )
    .await;
    assert!(ok, "{text}");
    let request: Value = serde_json::from_str(&text).unwrap();
    w.daemon
        .screen_requests
        .decide_action(
            &w.daemon,
            request["request_id"].as_str().unwrap(),
            "handover",
        )
        .unwrap();
    sleep(Duration::from_secs(1)).await;
    let (ok, text) = call(&mut other, "desktop_window", place("b", 1)).await;
    assert!(
        !ok && text.contains(screen_request::HANDOVER_OTHER_SESSION_BLOCK),
        "{text}"
    );
    let (ok, text) = call(&mut c, "desktop_window", place("b", 1)).await;
    assert!(!ok && text.contains("only `app-c`"), "{text}");
    let (ok, text) = call(&mut c, "desktop_window", place("c", 1)).await;
    assert!(ok, "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_click_by_id_follows_a_moved_window() {
    // Moved by this call, and moved by someone else.
    for by_tool in [true, false] {
        let w = world(if by_tool { "stale-own" } else { "stale-user" });
        w.daemon.set_fake_walks(vec![moved_elements(500)]);
        let mut s = snapshotted(&w);
        w.desk.focus("a");
        if by_tool {
            let (ok, text) = call(&mut s, "desktop_window", place("a", 500)).await;
            assert!(ok, "{text}");
        } else {
            w.desk.change("a", |x| x.rect.x = 500);
        }
        let (ok, text) = call(
            &mut s,
            "desktop_double_click",
            json!({ "element_id": "e1", "observe": "none" }),
        )
        .await;
        assert!(ok, "{text}");
        assert_eq!(w.daemon.fake_uinput_log(), ["double_click:Left:550,22"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_lane_moves_only_its_own_window() {
    let w = world("window-lanes");
    let mut s = w.session("a");
    let move_to = |id: &str| json!([{ "tool": "desktop_window", "args": place(id, 40) }]);
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[lane("a", move_to("b")), lane("b", move_to("b"))]),
    )
    .await;
    assert!(!ok && text.contains("its own window"), "{text}");
    assert!(w.desk.log().is_empty());
    let own = json!([{ "tool": "desktop_window", "args": { "x": 40 } }]);
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[lane("a", own.clone()), lane("b", own)]),
    )
    .await;
    assert!(ok, "{text}");
    assert_eq!(w.desk.log().len(), 2);
    assert!(
        w.desk
            .log()
            .contains(&"geometry b Some((40, 0)) None".to_string())
    );
}

fn waits(n: usize, ms: u64) -> Vec<Value> {
    vec![json!({ "tool": "desktop_wait", "args": { "ms": ms } }); n]
}

#[tokio::test(start_paused = true)]
async fn a_long_batch_reports_briefly_and_still_says_what_failed() {
    let w = world("long-batch");
    let mut s = w.session("a");
    let mut actions = waits(100, 1);
    actions[34] = json!({ "tool": "desktop_get_text", "args": { "element_id": "e4" } });
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        json!({ "actions": actions, "observe": "none" }),
    )
    .await;
    assert!(ok, "{text}");
    assert_eq!(
        text,
        "1-34 ok\n35. desktop_get_text: name: Secret (password field: contents are not read)\n36-97 ok\n98. desktop_wait: Waited 1ms\n99. desktop_wait: Waited 1ms\n100. desktop_wait: Waited 1ms\n"
    );
    let mut actions = waits(40, 1);
    actions[29] = json!({ "tool": "desktop_nope" });
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        json!({ "actions": actions, "observe": "none" }),
    )
    .await;
    assert!(
        !ok && text.starts_with("batch stopped at action 30 (`desktop_nope`)")
            && text.contains("29 earlier actions ran")
            && text.contains("29. desktop_wait"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_long_batch_ends_in_time_and_on_stop() {
    let w = world("long-time");
    let mut s = w.session("a");
    let args = json!({ "actions": waits(100, 2000), "observe": "none" });
    let t = Instant::now();
    let (ok, text) = call(&mut s, "desktop_batch", args.clone()).await;
    assert!(
        !ok && text.starts_with("batch stopped before action 26"),
        "{text}"
    );
    assert_eq!(t.elapsed().as_secs(), 50);
    // 20 steps may take as long as they ever did.
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        json!({ "actions": waits(20, 3000), "observe": "none" }),
    )
    .await;
    assert!(ok, "{text}");

    let t = Instant::now();
    let ((ok, text), ()) = tokio::join!(
        call(&mut s, "desktop_batch", args),
        after(5000, async { w.stop() })
    );
    assert!(
        !ok && text
            .starts_with("batch stopped at action 4 (`desktop_wait`): Input blocked: panic stop"),
        "{text}"
    );
    assert_eq!(t.elapsed().as_secs(), 6);
}

// --- desktop_fill ---

fn form() -> ElementMap {
    let mut off = el("e8", "entry", "Frozen", "/frozen");
    off.enabled = false;
    let row = |mut e: UiElement, x| {
        e.rect = Rect::new(x, 200, 80, 24);
        e
    };
    ElementMap::from_elements(vec![
        el("e1", "entry", "Full name", "/name"),
        el("e2", "entry", "Name", "/short"),
        el("e3", "combo box", "Plan", "/plan"),
        el("e4", "check box", "Agree", "/agree"),
        el("e5", "password text", "Secret", "/pw"),
        el("e6", "check box", "Publish now", "/publish"),
        el("e7", "check box", "Bare", "/bare"),
        off,
        el("e9", "push button", "Create", "/create"),
        row(el("e10", "label", "Email:", "/label"), 10),
        row(el("e11", "entry", "", "/mail"), 100),
        el("e12", "entry", "City one", "/city1"),
        el("e13", "entry", "City two", "/city2"),
        el("e14", "radio button", "Red", "/red"),
    ])
}

fn form_world(tag: &str) -> World {
    let w = world(tag);
    w.daemon.set_fake_walks(vec![form()]);
    let mut fake = FakeAtspi::default();
    let text = |editable| FakeAtspiNode {
        editable,
        text: "old".into(),
        ..Default::default()
    };
    let check = |toggles| FakeAtspiNode {
        actions: vec!["click".into()],
        action_succeeds: true,
        checked: Some(false),
        toggles,
        ..Default::default()
    };
    for path in [
        "/name", "/short", "/pw", "/mail", "/city1", "/city2", "/frozen",
    ] {
        fake.nodes.insert(path.into(), text(true));
    }
    for path in ["/agree", "/publish", "/red"] {
        fake.nodes.insert(path.into(), check(true));
    }
    let bare = FakeAtspiNode {
        checked: Some(false),
        ..Default::default()
    };
    fake.nodes.insert("/bare".into(), bare);
    let plan = FakeAtspiNode {
        options: vec!["Basic".into(), "Team".into()],
        ..Default::default()
    };
    fake.nodes.insert("/plan".into(), plan);
    let create = FakeAtspiNode {
        actions: vec!["click".into()],
        action_succeeds: true,
        ..Default::default()
    };
    fake.nodes.insert("/create".into(), create);
    w.daemon.set_fake_atspi(fake);
    w
}

fn fill(fields: Value) -> Value {
    json!({ "window_id": "a", "fields": fields, "observe": "none" })
}

fn good() -> Value {
    json!([
        { "name": "full name", "value": "Ada" },
        { "name": "Name", "value": "A" },
        { "name": "Plan", "value": "team" },
        { "name": "Agree", "value": true },
        { "near": "Email", "value": "ada@example.org" },
    ])
}

#[tokio::test(start_paused = true)]
async fn fill_writes_every_field_and_reads_it_back() {
    let w = form_world("fill-ok");
    let mut s = w.session("a");
    let mut args = fill(good());
    args["submit"] = json!("Create");
    let (ok, text) = call(&mut s, "desktop_fill", args).await;
    assert!(ok, "{text}");
    assert!(
        text.starts_with(
            "Filled 5 field(s), each read back from the app; submitted: Activated `Create`"
        ),
        "{text}"
    );
    assert!(text.contains("\n5 near \"Email\": ok"), "{text}");
    assert_eq!(
        w.daemon.fake_atspi_log(),
        [
            "set_text:/name:Ada",
            "set_text:/short:A",
            "pick:/plan:Team",
            "action:/agree:0:click",
            "set_text:/mail:ada@example.org",
            "action:/create:0:click",
        ]
    );
    // A box that is already right is left alone.
    let (ok, text) = call(
        &mut s,
        "desktop_fill",
        fill(json!([{ "name": "Agree", "value": true }])),
    )
    .await;
    assert!(ok && text.contains("ok (already)"), "{text}");
    assert_eq!(w.daemon.fake_atspi_log().len(), 6);
    let (_, review) = call(&mut s, "desktop_review", json!({})).await;
    assert!(review.contains("then submit with \"Create\""), "{review}");
}

#[tokio::test(start_paused = true)]
async fn fill_writes_nothing_when_any_field_is_a_problem() {
    let w = form_world("fill-problems");
    let mut s = w.session("a");
    let mut args = fill(json!([
        { "name": "Full name", "value": "Ada" },
        { "name": "Secret", "value": "hunter2" },
        { "name": "Frozen", "value": "x" },
        { "name": "City", "value": "x" },
        { "name": "Phone", "value": "x" },
        { "name": "Bare", "value": true },
        { "name": "Email", "value": "x" },
        { "name": "Agree", "value": "yes" },
        { "name": "Full name", "value": "Bo" },
    ]));
    args["submit"] = json!("Send");
    let (ok, text) = call(&mut s, "desktop_fill", args).await;
    assert!(
        !ok && text.starts_with("Nothing was written: 9 problem(s)"),
        "{text}"
    );
    for why in [
        "is a password field",
        "is disabled",
        "ambiguous, 2 match",
        "field 5 \"Phone\": not found",
        "GTK4",
        "pass it as `near`",
        "does not take a text value",
        "is the same element as field 1",
        "submit \"Send\": not found",
    ] {
        assert!(text.contains(why), "{why}: {text}");
    }
    assert!(!text.contains("hunter2"), "{text}");
    assert!(w.daemon.fake_atspi_log().is_empty());
}

#[tokio::test(start_paused = true)]
async fn fill_reports_what_a_field_holds_and_does_not_submit() {
    let w = form_world("fill-ignored");
    if let Some(n) = w.daemon.fake_atspi.lock().unwrap().as_mut() {
        n.nodes.get_mut("/short").unwrap().ignores_writes = true;
    }
    let mut s = w.session("a");
    let mut args = fill(good());
    args["submit"] = json!("Create");
    let t = Instant::now();
    let (ok, text) = call(&mut s, "desktop_fill", args).await;
    assert!(!ok, "{text}");
    assert!(
        text.starts_with(
            "1 of 5 fields not confirmed. \"Create\" was not pressed. Right: 1, 3, 4, 5"
        ),
        "{text}"
    );
    assert!(
        text.contains("2 \"Name\": holds \"old\", not \"A\""),
        "{text}"
    );
    assert!(t.elapsed() >= Duration::from_secs(3));
    assert!(
        !w.daemon
            .fake_atspi_log()
            .iter()
            .any(|l| l.contains("/create"))
    );
}

#[tokio::test(start_paused = true)]
async fn fill_keeps_every_guard() {
    let w = form_world("fill-guards");
    let mut s = w.session("a");
    let one = fill(json!([{ "name": "Full name", "value": "Ada" }]));

    w.daemon.set_allowed_workspaces(vec!["1".into()]);
    let (ok, text) = call(&mut s, "desktop_fill", one.clone()).await;
    assert!(
        !ok && text.starts_with("Input blocked: target window"),
        "{text}"
    );
    w.daemon.set_allowed_workspaces(Vec::new());

    w.daemon.set_confirm_before("publish,create");
    let gated = fill(json!([
        { "name": "Full name", "value": "Ada" },
        { "name": "Publish now", "value": true },
    ]));
    let (ok, text) = call(&mut s, "desktop_fill", gated).await;
    assert!(!ok && text.contains("needs the user's approval"), "{text}");
    assert!(w.daemon.fake_atspi_log().is_empty());
    let mut args = one.clone();
    args["submit"] = json!("Create");
    let (ok, text) = call(&mut s, "desktop_fill", args).await;
    assert!(
        !ok && text.starts_with("All 1 fields are confirmed") && text.contains("approval"),
        "{text}"
    );
    assert_eq!(w.daemon.fake_atspi_log(), ["set_text:/name:Ada"]);
    w.daemon.set_confirm_before("");

    w.daemon.set_lock_guard(SessionLockGuard::with_probe(
        Arc::new(StaticLockProbe(LockState::Locked)),
        Duration::ZERO,
    ));
    let (ok, text) = call(&mut s, "desktop_fill", one.clone()).await;
    assert!(!ok && text.contains("locked"), "{text}");
    w.daemon.set_lock_guard(SessionLockGuard::with_probe(
        Arc::new(StaticLockProbe(LockState::Unlocked)),
        Duration::ZERO,
    ));

    w.stop();
    let (ok, text) = call(&mut s, "desktop_fill", one.clone()).await;
    assert!(
        !ok && text.starts_with("Input blocked: panic stop"),
        "{text}"
    );
    assert_eq!(w.daemon.fake_atspi_log().len(), 1);

    let daemon = SharedDaemon::with_state_dir(Box::new(w.desk.clone()), true, w.dir.join("ro"));
    let mut ro = ClientSession::new(daemon, "ro");
    let (ok, text) = call(&mut ro, "desktop_fill", one).await;
    assert!(!ok && text.starts_with("Read-only mode"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn fill_stops_at_a_panic_stop_between_fields() {
    let w = form_world("fill-stop");
    let mut s = w.session("a");
    let args = fill(json!([
        { "name": "Red", "value": true },
        { "name": "Full name", "value": "Ada" },
    ]));
    // The radio button never shows the press: the stop arrives while it is waited for.
    if let Some(f) = w.daemon.fake_atspi.lock().unwrap().as_mut() {
        f.nodes.get_mut("/red").unwrap().toggles = false;
    }
    let ((ok, text), ()) = tokio::join!(
        call(&mut s, "desktop_fill", args),
        after(100, async { w.stop() })
    );
    assert!(!ok && text.contains("panic stop"), "{text}");
    assert_eq!(w.daemon.fake_atspi_log(), ["action:/red:0:click"]);
}

#[tokio::test(start_paused = true)]
async fn fill_is_background_input_in_batches_and_lanes() {
    let w = form_world("fill-batch");
    let mut s = w.session("u");
    let step = json!({ "tool": "desktop_fill", "args": fill(json!([{ "name": "Full name", "value": "Ada" }])) });
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        json!({ "actions": [step], "observe": "none" }),
    )
    .await;
    assert!(
        ok && text.starts_with("1. desktop_fill: Filled 1 field(s)"),
        "{text}"
    );
    assert!(is_background_call(
        "desktop_fill",
        &json!({ "pointer": true })
    ));
    assert!(is_mutating_tool("desktop_fill"));

    let lane_fill = |v: &str| json!([{ "tool": "desktop_fill", "args": { "fields": [{ "name": "Full name", "value": v }] } }]);
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[lane("a", lane_fill("x")), lane("b", lane_fill("y"))]),
    )
    .await;
    assert!(ok, "{text}");
    assert_eq!(text.matches("Filled 1 field(s)").count(), 2, "{text}");

    let other = json!([{ "tool": "desktop_fill", "args": { "window_id": "c", "fields": [{ "name": "Full name", "value": "z" }] } }]);
    let (ok, text) = call(
        &mut s,
        "desktop_batch",
        lanes(&[lane("a", other), lane("b", lane_fill("y"))]),
    )
    .await;
    assert!(!ok && text.contains("is not the lane's"), "{text}");
    assert_eq!(w.daemon.fake_atspi_log().len(), 3);
    assert!(w.desk.log().is_empty(), "no focus or window moves");
}

#[tokio::test(start_paused = true)]
async fn a_hidden_firefox_confirms_only_text_that_was_seen_to_change() {
    let w = form_world("fill-gecko");
    w.desk.change("a", |win| win.class = "firefox".into());
    *w.desk.visible.lock().unwrap() = Some(vec!["1".into()]);
    let mut s = w.session("a");
    let fields = json!([
        { "name": "Full name", "value": "Ada" },
        { "name": "Agree", "value": true },
    ]);
    let (ok, text) = call(&mut s, "desktop_fill", fill(fields.clone())).await;
    assert!(
        !ok && text.starts_with("1 of 2 fields not confirmed. Right: 1;"),
        "{text}"
    );
    assert!(
        text.contains("2 \"Agree\": reads as wanted, but can't be confirmed"),
        "{text}"
    );
    assert!(text.contains("window is hidden"), "{text}");
    // The second time the text reads as wanted before the write: that proves nothing either.
    let (ok, text) = call(&mut s, "desktop_fill", fill(fields.clone())).await;
    assert!(!ok && text.starts_with("2 of 2 fields"), "{text}");
    // On screen, what is read is believed.
    *w.desk.visible.lock().unwrap() = Some(vec!["9".into()]);
    let (ok, text) = call(&mut s, "desktop_fill", fill(fields)).await;
    assert!(ok, "{text}");
}

#[tokio::test(start_paused = true)]
async fn the_arguments_of_another_tool_do_not_mislead_the_guards() {
    let w = world("stray-fields");
    let s = w.session("a");
    let mut args = press("e1", 0);
    args["fields"] = json!([]);
    args["window_id"] = json!("u");
    let windows = w.desk.windows.lock().unwrap().clone();
    let of = s.background_window(&args, &windows).map(|x| x.id.clone());
    assert_eq!(of.as_deref(), Some("a"));
    w.daemon.set_allowed_workspaces(vec!["1".into()]);
    let blocked = s
        .preflight_background_workspace("desktop_press", &args, Some(&windows))
        .await;
    assert!(blocked.is_err());
}
