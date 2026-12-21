//! Executable spec: runs the `json request` / `json response` examples of docs/PROTOCOL.md
//! against an in-process daemon listening on a real Unix socket. No desktop, no input is sent.
//!
//! Matching rules (PROTOCOL.md §7): objects need the same keys and arrays the same length; the
//! string `"*"` matches any value; a string containing `*` is a glob; two strings that both
//! parse as JSON are compared as JSON.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use image::RgbImage;
use linux_desktop_mcp::backends::CompositorBackend;
use linux_desktop_mcp::mcp::SharedDaemon;
use linux_desktop_mcp::session_lock::{LockProbe, LockState, SessionLockGuard};
use linux_desktop_mcp::types::{Rect, WindowInfo};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

struct DocBackend;

struct UnlockedProbe;

#[async_trait]
impl LockProbe for UnlockedProbe {
    async fn probe(&self) -> LockState {
        LockState::Unlocked
    }
}

#[async_trait]
impl CompositorBackend for DocBackend {
    fn name(&self) -> &'static str {
        "doc-test"
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(vec![])
    }
    async fn focus_window(&self, _window_id: &str) -> Result<()> {
        Ok(())
    }
    async fn capture_screen(&self, _region: Option<Rect>) -> Result<RgbImage> {
        Ok(RgbImage::new(16, 16))
    }
    async fn desktop_bounds(&self) -> Result<Rect> {
        Ok(Rect::new(0, 0, 1920, 1080))
    }
    async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        Ok(Some((812, 440)))
    }
}

/// `(request, response)` pairs from the fenced blocks, in document order.
fn extract_examples(md: &str) -> Vec<(String, String)> {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut cur: Option<(String, String)> = None;
    for line in md.lines() {
        let t = line.trim_end();
        match &mut cur {
            None => {
                if let Some(tag) = t.strip_prefix("```") {
                    cur = Some((tag.trim().to_string(), String::new()));
                }
            }
            Some((tag, body)) => {
                if t == "```" {
                    if tag == "json request" || tag == "json response" {
                        blocks.push((std::mem::take(tag), std::mem::take(body)));
                    }
                    cur = None;
                } else {
                    body.push_str(line);
                    body.push('\n');
                }
            }
        }
    }
    let mut pairs = Vec::new();
    let mut it = blocks.into_iter();
    while let Some((tag, body)) = it.next() {
        assert_eq!(
            tag, "json request",
            "`json response` block without a request"
        );
        let (rtag, rbody) = it.next().expect("`json request` block without a response");
        assert_eq!(rtag, "json response", "request not followed by a response");
        pairs.push((body, rbody));
    }
    pairs
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if parts.len() == 1 {
        return pattern == text;
    }
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

fn matches(expected: &Value, actual: &Value, path: &str) -> Result<(), String> {
    match (expected, actual) {
        (Value::String(e), _) if e == "*" => Ok(()),
        (Value::String(e), Value::String(a)) => {
            let as_json = |s: &str| {
                serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(|v| v.is_object() || v.is_array())
            };
            if let (Some(ej), Some(aj)) = (as_json(e), as_json(a)) {
                return matches(&ej, &aj, &format!("{path} (embedded JSON)"));
            }
            if e.contains('*') && glob_match(e, a) || e == a {
                Ok(())
            } else {
                Err(format!("{path}: expected {e:?}, got {a:?}"))
            }
        }
        (Value::Object(e), Value::Object(a)) => {
            for k in e.keys() {
                if !a.contains_key(k) {
                    return Err(format!("{path}: missing key `{k}` in {actual}"));
                }
            }
            for k in a.keys() {
                if !e.contains_key(k) {
                    return Err(format!("{path}: unexpected key `{k}` (doc: {expected})"));
                }
            }
            e.iter()
                .try_for_each(|(k, ev)| matches(ev, &a[k], &format!("{path}.{k}")))
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                return Err(format!(
                    "{path}: expected {} items, got {}",
                    e.len(),
                    a.len()
                ));
            }
            e.iter()
                .zip(a)
                .enumerate()
                .try_for_each(|(i, (ev, av))| matches(ev, av, &format!("{path}[{i}]")))
        }
        (e, a) if e == a => Ok(()),
        (e, a) => Err(format!("{path}: expected {e}, got {a}")),
    }
}

#[test]
fn matcher_rules() {
    let m = |e: &str, a: &str| {
        matches(
            &serde_json::from_str(e).unwrap(),
            &serde_json::from_str(a).unwrap(),
            "$",
        )
    };
    assert!(m(r#"{"a":"*"}"#, r#"{"a":[1,2]}"#).is_ok());
    assert!(m(r#"{"a":"x*z"}"#, r#"{"a":"xyz"}"#).is_ok());
    assert!(m(r#"{"a":"x*z"}"#, r#"{"a":"xy"}"#).is_err());
    assert!(m(r#"{"a":1}"#, r#"{"a":1,"b":2}"#).is_err());
    assert!(m(r#"{"a":1,"b":2}"#, r#"{"a":1}"#).is_err());
    assert!(m(r#"{"a":"{\"k\":1}"}"#, r#"{"a":"{ \"k\": 1 }"}"#).is_ok());
    assert!(m(r#"{"a":[1]}"#, r#"{"a":[1,2]}"#).is_err());
    assert!(glob_match("a*b*c", "aXbYc") && !glob_match("a*b*c", "aXcYb"));
}

#[test]
fn doc_has_executable_examples() {
    let md = std::fs::read_to_string(doc_path()).unwrap();
    let pairs = extract_examples(&md);
    assert!(pairs.len() >= 4, "found only {} example pairs", pairs.len());
    assert!(
        pairs
            .iter()
            .any(|(rq, _)| rq.contains(r#""method":"initialize""#)),
        "the handshake example must be tagged request/response"
    );
}

fn doc_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/PROTOCOL.md")
}

#[tokio::test]
async fn protocol_doc_examples_match_the_daemon() {
    let md = std::fs::read_to_string(doc_path()).expect("read docs/PROTOCOL.md");
    let pairs = extract_examples(&md);
    assert!(!pairs.is_empty());

    let dir = std::env::temp_dir().join(format!("ldm-protodoc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("d.sock");
    let daemon = SharedDaemon::with_state_dir(Box::new(DocBackend), false, dir.join("state"));
    daemon.set_a11y_available_override(Some(false));
    daemon.set_lock_guard(SessionLockGuard::with_probe(
        Arc::new(UnlockedProbe),
        Duration::from_secs(60),
    ));
    let serve = {
        let (d, s) = (daemon.clone(), sock.clone());
        tokio::spawn(async move { d.run_unix_socket(&s).await })
    };
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(&sock).await {
            stream = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stream = stream.expect("daemon did not start listening");
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);

    for (i, (req, expected)) in pairs.iter().enumerate() {
        let req_v: Value = serde_json::from_str(req)
            .unwrap_or_else(|e| panic!("example {} request is not JSON: {e}\n{req}", i + 1));
        let exp_v: Value = serde_json::from_str(expected)
            .unwrap_or_else(|e| panic!("example {} response is not JSON: {e}\n{expected}", i + 1));
        wr.write_all(format!("{req_v}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), rd.read_line(&mut line))
            .await
            .expect("daemon reply timed out")
            .unwrap();
        let actual: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("example {}: reply is not JSON: {e}\n{line}", i + 1));
        if let Err(msg) = matches(&exp_v, &actual, "$") {
            panic!(
                "PROTOCOL.md example {} ({}) drifted from the implementation:\n{msg}\nrequest:  {req_v}\nexpected: {exp_v}\nactual:   {actual}",
                i + 1,
                req_v["method"]
            );
        }
    }
    serve.abort();
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
