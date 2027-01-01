//! `desktop_tab` against a fake DevTools server on a loopback port, in this process.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::activity;
use crate::backends::CompositorBackend;
use crate::mcp::{SharedDaemon, is_background_call};
use crate::session_lock::{LockState, SessionLockGuard, StaticLockProbe};

/// What the fake browser shows, and what it was told to do.
#[derive(Default)]
struct Browser {
    url: String,
    /// `(target id, title, visibility)`
    tabs: Vec<(String, String, String)>,
    ws_url: Option<String>,
    value: String,
    /// The page rewrites what is typed.
    uppercases: bool,
    covered: Option<&'static str>,
    hit_label: String,
    default_button: String,
    focused: u64,
    scrolled: u64,
    /// Input and script calls.
    log: Vec<String>,
}

type Shared = Arc<Mutex<Browser>>;

fn ax(id: u64, role: &str, name: &str, value: Option<&str>, focused: bool) -> Value {
    let mut n = json!({
        "nodeId": id.to_string(), "backendDOMNodeId": id, "role": { "value": role },
        "name": { "value": name }, "properties": [{ "name": "focusable", "value": { "value": true } }],
    });
    if let Some(v) = value {
        n["value"] = json!({ "value": v });
    }
    if focused {
        n["properties"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "focused", "value": { "value": true } }));
    }
    n
}

fn tree(b: &Browser) -> Value {
    let f = |id| b.focused == id;
    let mut nodes = vec![
        ax(2, "textbox", "Name", Some(&b.value), f(2)),
        ax(3, "textbox", "Secret", Some("••••"), f(3)),
        ax(4, "button", "Publish", None, f(4)),
        ax(5, "button", "OK", None, f(5)),
        ax(6, "button", "Delete", None, false),
        ax(7, "button", "Delete", None, false),
        ax(8, "combobox", "Plan", Some("Basic"), false),
    ];
    nodes[1]["childIds"] = json!(["30"]);
    let mut bullets = ax(30, "StaticText", "••••", None, false);
    bullets["nodeId"] = json!("30");
    let ids: Vec<String> = (2..9).map(|i| i.to_string()).collect();
    nodes.insert(
        0,
        json!({ "nodeId": "1", "role": { "value": "RootWebArea" }, "childIds": ids }),
    );
    nodes.push(bullets);
    json!({ "nodes": nodes })
}

fn answer(b: &mut Browser, method: &str, p: &Value) -> Value {
    let node = |v: &Value| v.as_str().and_then(|s| s[1..].parse::<u64>().ok());
    match method {
        "Page.getFrameTree" => {
            json!({ "frameTree": { "frame": { "id": "F", "url": b.url } } })
        }
        "Accessibility.getFullAXTree" => tree(b),
        "DOM.resolveNode" => {
            json!({ "object": { "objectId": format!("o{}", p["backendNodeId"]) } })
        }
        "Runtime.evaluate" => {
            json!({ "result": { "value": "hidden" } })
        }
        "Runtime.callFunctionOn" => {
            let on = node(&p["objectId"]).unwrap_or(0);
            let f = p["functionDeclaration"].as_str().unwrap();
            let arg = &p["arguments"][0]["value"];
            let value = if f == SECRET {
                json!(on == 3)
            } else if f == HIT {
                match b.covered {
                    Some("cover") => Value::Null,
                    refuse => {
                        json!({ "labels": [b.hit_label], "refuse": refuse.unwrap_or("") })
                    }
                }
            } else if f == PREPARE {
                json!(if on == 8 { "select" } else { "plain" })
            } else if f == VALUE {
                json!(if on == 8 { "Team" } else { &b.value })
            } else if f == SELECT {
                if arg == "Team" {
                    b.log.push("select".into());
                    json!({ "chosen": "Team" })
                } else {
                    json!({ "options": ["Basic", "Team"] })
                }
            } else if f == FOCUSED {
                json!(true)
            } else if f == DEFAULT_BUTTON {
                json!(b.default_button)
            } else {
                panic!("a function that is not ours: {f}")
            };
            json!({ "result": { "value": value } })
        }
        "DOM.scrollIntoViewIfNeeded" => {
            b.scrolled = p["backendNodeId"].as_u64().unwrap();
            json!({})
        }
        "DOM.getContentQuads" => json!({ "quads": [[0, 0, 10, 0, 10, 10, 0, 10]] }),
        "Page.getLayoutMetrics" => {
            json!({ "cssVisualViewport": { "pageX": 0, "pageY": 1000 } })
        }
        // In document coordinates: the view is scrolled.
        "DOM.getNodeForLocation" => {
            assert_eq!((p["x"].as_i64(), p["y"].as_i64()), (Some(5), Some(1005)));
            json!({ "backendNodeId": b.scrolled })
        }
        "DOM.focus" => {
            b.focused = p["backendNodeId"].as_u64().unwrap();
            json!({})
        }
        "Input.insertText" => {
            let text = p["text"].as_str().unwrap();
            b.value = if b.uppercases {
                text.to_uppercase()
            } else {
                text.to_string()
            };
            b.log.push(format!("text {text}"));
            json!({})
        }
        "Input.dispatchMouseEvent" => {
            if p["type"] == "mousePressed" {
                b.log.push(format!("click {}", b.scrolled));
            }
            json!({})
        }
        "Input.dispatchKeyEvent" => {
            if p["type"] == "keyDown" {
                b.log.push(format!("key {}", p["key"].as_str().unwrap()));
            }
            json!({})
        }
        "Page.enable" | "Emulation.setFocusEmulationEnabled" => json!({}),
        other => panic!("unexpected {other}"),
    }
}

async fn serve(mut s: TcpStream, port: u16, browser: Shared) -> Option<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(s.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).ok()?;
    if head.starts_with("GET /json/list") {
        let body = {
            let b = browser.lock().unwrap();
            let list: Vec<Value> = b
                .tabs
                .iter()
                .map(|(id, title, _)| {
                    json!({ "id": id, "type": "page", "title": title,
                        "webSocketDebuggerUrl": b.ws_url.clone().unwrap_or_else(|| format!("ws://127.0.0.1:{port}/devtools/page/{id}")) })
                })
                .collect();
            json!(list).to_string()
        };
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        return s.write_all(reply.as_bytes()).await.ok();
    }
    let id = head.split(['/', ' ']).nth(4)?.to_string();
    s.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
        .await
        .ok()?;
    loop {
        let mut h = [0; 2];
        s.read_exact(&mut h).await.ok()?;
        let length = match h[1] & 0x7f {
            126 => u64::from(s.read_u16().await.ok()?),
            127 => s.read_u64().await.ok()?,
            n => u64::from(n),
        };
        let mut mask = [0; 4];
        s.read_exact(&mut mask).await.ok()?;
        let mut body = vec![0; length as usize];
        s.read_exact(&mut body).await.ok()?;
        for (i, b) in body.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        let request: Value = serde_json::from_slice(&body).ok()?;
        let result = {
            let mut b = browser.lock().unwrap();
            if request["method"] == "Runtime.evaluate" {
                let state = b.tabs.iter().find(|t| t.0 == id)?.2.clone();
                json!({ "result": { "value": state } })
            } else {
                answer(
                    &mut b,
                    request["method"].as_str().unwrap(),
                    &request["params"],
                )
            }
        };
        let reply = json!({ "id": request["id"], "result": result }).to_string();
        let mut frame = vec![0x81, 127];
        frame.extend((reply.len() as u64).to_be_bytes());
        frame.extend(reply.as_bytes());
        s.write_all(&frame).await.ok()?;
    }
}

#[derive(Clone, Default)]
struct Desk(Arc<Mutex<Vec<WindowInfo>>>);

#[async_trait]
impl CompositorBackend for Desk {
    fn name(&self) -> &'static str {
        "desk"
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn focus_window(&self, _id: &str) -> Result<()> {
        panic!("desktop_tab must not focus anything")
    }
    async fn capture_screen(&self, _r: Option<Rect>) -> Result<image::RgbImage> {
        Ok(image::RgbImage::new(4, 4))
    }
    async fn desktop_bounds(&self) -> Result<Rect> {
        Ok(Rect::new(0, 0, 1920, 1080))
    }
}

struct World {
    desk: Desk,
    daemon: Arc<SharedDaemon>,
    browser: Shared,
    dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn win(id: &str, pid: i32, title: &str) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        class: "google-chrome".into(),
        title: title.into(),
        workspace: "9".into(),
        rect: Rect::new(0, 0, 800, 600),
        focused: false,
        pid: Some(pid),
    }
}

async fn world(tag: &str, read_only: bool) -> World {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let browser: Shared = Arc::new(Mutex::new(Browser {
        url: "https://example.org/signup?token=abc".into(),
        tabs: vec![("A1".into(), "Signup".into(), "hidden".into())],
        value: "old".into(),
        ..Browser::default()
    }));
    let served = Arc::clone(&browser);
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, port, Arc::clone(&served)));
        }
    });
    let desk = Desk::default();
    *desk.0.lock().unwrap() = vec![win(
        "w",
        std::process::id() as i32,
        "Signup - Google Chrome",
    )];
    let dir = std::env::temp_dir().join(format!("ldm-tab-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = SharedDaemon::with_state_dir(Box::new(desk.clone()), read_only, dir.clone());
    daemon.set_devtools_ports(vec![port]);
    World {
        desk,
        daemon,
        browser,
        dir,
    }
}

impl World {
    fn session(&self) -> ClientSession {
        ClientSession::new(Arc::clone(&self.daemon), "t")
    }

    fn inputs(&self) -> Vec<String> {
        self.browser.lock().unwrap().log.clone()
    }
}

async fn request(s: &mut ClientSession, method: &str, params: Value) -> Value {
    s.handle_request(json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .await
        .unwrap()["result"]
        .clone()
}

async fn call(s: &mut ClientSession, name: &str, args: Value) -> (bool, String) {
    let r = request(s, "tools/call", json!({ "name": name, "arguments": args })).await;
    let text = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    (r["isError"] != true, text)
}

async fn tab(s: &mut ClientSession, mut args: Value) -> (bool, String) {
    args["window_id"] = json!("w");
    call(s, "desktop_tab", args).await
}

fn press(name: &str) -> Value {
    json!({ "target": { "name": name }, "press": true })
}

fn typed(name: &str, text: &str) -> Value {
    json!({ "target": { "name": name }, "text": text })
}

#[tokio::test]
async fn the_tool_is_listed_only_with_a_port_and_is_small() {
    let w = world("list", false).await;
    let mut s = w.session();
    let names = |v: Value| v["tools"].to_string();
    assert!(names(request(&mut s, "tools/list", json!({})).await).contains("desktop_tab"));
    w.daemon.set_devtools_ports(Vec::new());
    assert!(!names(request(&mut s, "tools/list", json!({})).await).contains("desktop_tab"));
    let off = tab(&mut s, json!({})).await;
    assert!(!off.0 && off.1.contains("is off"), "{off:?}");
    let def = tool_definition();
    assert!(def["description"].as_str().unwrap().len() <= 100);
    let bytes = def.to_string().len();
    assert!(bytes < 800, "{bytes}");
}

#[tokio::test]
async fn reads_the_page_without_password_contents_and_acts_in_it() {
    let w = world("act", false).await;
    let mut s = w.session();
    let (ok, page) = tab(&mut s, json!({})).await;
    assert!(ok, "{page}");
    assert!(
        page.starts_with("tab \"Signup\" https://example.org/signup (window w)"),
        "{page}"
    );
    assert!(
        page.contains("in Name =old") && page.contains("pwd Secret"),
        "{page}"
    );
    assert!(!page.contains('•') && !page.contains("token"), "{page}");
    assert!(w.inputs().is_empty());

    let r = tab(&mut s, typed("Name", "Ada $(x) \"q\"")).await;
    assert!(r.0 && r.1.contains("~ in Name ="), "{r:?}");
    let r = tab(&mut s, press("OK")).await;
    assert!(r.0 && r.1.contains("Pressed btn \"OK\""), "{r:?}");
    let r = tab(&mut s, typed("Plan", "Team")).await;
    assert!(r.0, "{r:?}");
    let r = tab(&mut s, typed("Plan", "Gold")).await;
    assert!(!r.0 && r.1.contains("Basic, Team"), "{r:?}");
    let r = tab(&mut s, json!({ "key": "pagedown" })).await;
    assert!(r.0, "{r:?}");
    assert_eq!(
        w.inputs(),
        ["text Ada $(x) \"q\"", "click 5", "select", "key PageDown"]
    );

    w.browser.lock().unwrap().uppercases = true;
    let r = tab(&mut s, typed("Name", "low")).await;
    assert!(!r.0 && r.1.contains("holds \"LOW\", not \"low\""), "{r:?}");
}

#[tokio::test]
async fn a_password_field_is_never_written() {
    let w = world("pw", false).await;
    let mut s = w.session();
    for args in [
        typed("Secret", "hunter2"),
        press("Secret"),
        json!({ "target": { "name": "Secret" }, "key": "enter" }),
    ] {
        let r = tab(&mut s, args).await;
        assert!(!r.0 && r.1.contains("password field"), "{r:?}");
    }
    assert!(w.inputs().is_empty());
    let review = call(&mut s, "desktop_review", json!({ "all": true })).await;
    assert!(!review.1.contains("hunter2"), "{}", review.1);
}

#[tokio::test]
async fn ambiguous_names_bad_arguments_and_covered_targets_send_nothing() {
    let w = world("amb", false).await;
    let mut s = w.session();
    let r = tab(&mut s, press("Delete")).await;
    assert!(!r.0 && r.1.contains("ambiguous, 2 match"), "{r:?}");
    let r = tab(&mut s, press("Missing")).await;
    assert!(!r.0 && r.1.contains("not found"), "{r:?}");
    for bad in [
        json!({ "target": { "name": "OK" } }),
        json!({ "press": true }),
        json!({ "key": "f5" }),
        json!({ "target": { "name": "OK" }, "press": true, "key": "enter" }),
        json!({ "target": { "name": "Name" }, "text": 1 }),
    ] {
        assert!(!tab(&mut s, bad.clone()).await.0, "{bad}");
    }
    for (covered, why) in [
        ("cover", "covers"),
        ("file", "file chooser"),
        ("download", "downloads"),
    ] {
        w.browser.lock().unwrap().covered = Some(covered);
        let r = tab(&mut s, press("OK")).await;
        assert!(!r.0 && r.1.contains(why), "{r:?}");
    }
    assert!(w.inputs().is_empty(), "{:?}", w.inputs());
    w.browser.lock().unwrap().covered = None;
    let r = tab(
        &mut s,
        json!({ "target": { "name": "Delete", "nth": 1 }, "press": true }),
    )
    .await;
    assert!(r.0, "{r:?}");
}

#[tokio::test]
async fn read_only_stop_lock_and_workspace_leave_reading_only() {
    let w = world("ro", true).await;
    let mut s = w.session();
    assert!(tab(&mut s, json!({})).await.0);
    let r = tab(&mut s, press("OK")).await;
    assert!(!r.0 && r.1.contains("Read-only"), "{r:?}");

    let w2 = world("stop", false).await;
    let mut s = w2.session();
    activity::engage_stop(&w2.dir).unwrap();
    let r = tab(&mut s, typed("Name", "x")).await;
    assert!(!r.0 && r.1.contains("panic stop"), "{r:?}");
    assert!(tab(&mut s, json!({})).await.0);

    let w3 = world("lock", false).await;
    let mut s = w3.session();
    w3.daemon.set_lock_guard(SessionLockGuard::with_probe(
        Arc::new(StaticLockProbe(LockState::Locked)),
        Duration::ZERO,
    ));
    let r = tab(&mut s, press("OK")).await;
    assert!(!r.0 && r.1.contains("locked"), "{r:?}");

    let w4 = world("ws", false).await;
    let mut s = w4.session();
    w4.daemon.set_allowed_workspaces(vec!["2".into()]);
    let r = tab(&mut s, press("OK")).await;
    assert!(!r.0 && r.1.contains("allowed: 2"), "{r:?}");
    for w in [&w, &w2, &w3, &w4] {
        assert!(w.inputs().is_empty(), "{:?}", w.inputs());
    }
}

#[tokio::test]
async fn confirm_before_covers_press_and_enter_by_name() {
    let w = world("gate", false).await;
    w.daemon.set_confirm_before("Publish");
    let mut s = w.session();
    let r = tab(&mut s, press("Publish")).await;
    assert!(!r.0 && r.1.contains("approval"), "{r:?}");
    // What the click would land in counts too.
    w.browser.lock().unwrap().hit_label = "Publish".into();
    let r = tab(&mut s, press("OK")).await;
    assert!(!r.0 && r.1.contains("approval"), "{r:?}");
    let r = tab(
        &mut s,
        json!({ "target": { "name": "Publish", "role": "btn" }, "key": "enter" }),
    )
    .await;
    assert!(!r.0 && r.1.contains("approval"), "{r:?}");
    // Enter in a field presses the form's button.
    w.browser.lock().unwrap().default_button = "Publish post".into();
    let r = tab(
        &mut s,
        json!({ "target": { "name": "Name" }, "key": "enter" }),
    )
    .await;
    assert!(!r.0 && r.1.contains("Publish post"), "{r:?}");
    assert!(w.inputs().is_empty(), "{:?}", w.inputs());
}

#[tokio::test]
async fn browser_pages_are_only_read() {
    for url in [
        "chrome://settings",
        "devtools://x",
        "chrome-extension://a/p.html",
        "about:flags",
    ] {
        assert!(browser_page(url), "{url}");
    }
    assert!(!browser_page("about:blank") && !browser_page("file:///tmp/a.html"));
    let w = world("chrome", false).await;
    w.browser.lock().unwrap().url = "chrome://settings".into();
    let mut s = w.session();
    assert!(tab(&mut s, json!({})).await.0);
    let r = tab(&mut s, press("OK")).await;
    assert!(!r.0 && r.1.contains("only be read"), "{r:?}");
    assert!(w.inputs().is_empty());
}

#[tokio::test]
async fn the_port_must_belong_to_the_window_and_the_tab_must_be_certain() {
    let w = world("own", false).await;
    let mut s = w.session();
    w.desk.0.lock().unwrap()[0].pid = Some(i32::MAX);
    let r = tab(&mut s, json!({})).await;
    assert!(!r.0 && r.1.contains("belongs to the process"), "{r:?}");
    let me = std::process::id() as i32;
    w.desk.0.lock().unwrap()[0].pid = Some(me);

    w.browser.lock().unwrap().ws_url = Some("ws://10.0.0.1:9222/devtools/page/A1".into());
    let r = tab(&mut s, json!({})).await;
    assert!(!r.0 && r.1.contains("somewhere else"), "{r:?}");
    w.browser.lock().unwrap().ws_url = None;

    w.desk.0.lock().unwrap()[0].title = "Other - Google Chrome".into();
    let r = tab(&mut s, json!({})).await;
    assert!(!r.0 && r.1.contains("No tab"), "{r:?}");
    w.desk.0.lock().unwrap()[0].title = "Signup - Google Chrome".into();

    w.desk
        .0
        .lock()
        .unwrap()
        .push(win("w2", me, "Signup - Google Chrome"));
    let r = tab(&mut s, json!({})).await;
    assert!(!r.0 && r.1.contains("same title"), "{r:?}");
    w.desk.0.lock().unwrap().pop();

    w.browser
        .lock()
        .unwrap()
        .tabs
        .push(("B2".into(), "Signup".into(), "hidden".into()));
    let r = tab(&mut s, press("OK")).await;
    assert!(!r.0 && r.1.contains("2 tabs are titled"), "{r:?}");
    w.browser.lock().unwrap().tabs[1].2 = "visible".into();
    assert!(tab(&mut s, json!({})).await.0);
    assert!(w.inputs().is_empty());
}

#[tokio::test]
async fn background_in_batches_and_lanes_and_the_journal_is_short() {
    assert!(is_background_call("desktop_tab", &json!({})));
    assert!(!activity::is_mutating_call(
        "desktop_tab",
        &json!({ "press": false })
    ));
    assert!(activity::is_mutating_call(
        "desktop_tab",
        &json!({ "key": "tab" })
    ));
    let w = world("batch", false).await;
    let mut s = w.session();
    let long = "a".repeat(200);
    let r = call(
        &mut s,
        "desktop_batch",
        json!({ "actions": [
            { "tool": "desktop_tab", "args": { "window_id": "w", "target": { "name": "Name" }, "text": long } },
            { "tool": "desktop_tab", "args": { "window_id": "w" } },
        ] }),
    )
    .await;
    assert!(r.0 && !r.1.contains(&long), "{r:?}");
    let review = call(&mut s, "desktop_review", json!({})).await.1;
    assert!(review.contains("tab: type into \"Name\""), "{review}");
    assert!(!review.contains(&long), "{review}");

    let other = win("o", 1, "Other");
    w.desk.0.lock().unwrap().push(other);
    let r = call(
        &mut s,
        "desktop_batch",
        json!({ "lanes": [
            { "window_id": "w", "actions": [{ "tool": "desktop_tab", "args": press("OK") }] },
            { "window_id": "o", "actions": [{ "tool": "desktop_wait", "args": { "ms": 1 } }] },
        ] }),
    )
    .await;
    assert!(r.0 && r.1.contains("Pressed btn \"OK\""), "{r:?}");
    let r = call(
        &mut s,
        "desktop_batch",
        json!({ "lanes": [
            { "window_id": "w", "actions": [{ "tool": "desktop_tab", "args": { "window_id": "o", "key": "tab" } }] },
            { "window_id": "o", "actions": [{ "tool": "desktop_wait", "args": { "ms": 1 } }] },
        ] }),
    )
    .await;
    assert!(!r.0 && r.1.contains("not the lane's"), "{r:?}");
}
