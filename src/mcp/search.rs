//! `desktop_snapshot` with `query`: search the session's last read of a window instead of listing
//! it again. The matching itself is in [`crate::a11y::search`].

use std::fmt::Write as _;

use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use tokio::time::Instant;

use super::targets::SEARCH_MAX_ELEMENTS;
use super::{ClientSession, pick_window, text_content};
use crate::a11y::element_map::DEFAULT_MAX_TOKENS;
use crate::a11y::search::{DEFAULT_MAX_HITS, Found, SearchOpts, search, words};
use crate::types::WindowInfo;

/// When and how completely `ClientSession::elements` was read.
#[derive(Debug, Clone)]
pub(super) struct LastRead {
    at: Instant,
    title: String,
    /// What ended the walk early, if anything did.
    incomplete: Option<&'static str>,
    /// Scrolled-out elements that were counted but not read.
    left_out: usize,
    /// A new read may well find more than this one did.
    pub(super) improvable: bool,
    /// Input was sent, or time was given to the app, since this read.
    outdated: bool,
}

impl LastRead {
    /// `left_out` is `None` for a walk that kept scrolled-out elements (and up to
    /// the caller's limit): the most a read can get.
    pub(super) fn new(
        window: Option<&WindowInfo>,
        page_nodes: Option<usize>,
        incomplete: Option<&'static str>,
        left_out: Option<usize>,
    ) -> Self {
        let loading = page_nodes == Some(0);
        Self {
            at: Instant::now(),
            title: window.map(|w| w.title.clone()).unwrap_or_default(),
            incomplete: if loading {
                Some("a page without content, maybe still loading")
            } else {
                incomplete
            },
            left_out: left_out.unwrap_or(0),
            improvable: loading || left_out.is_some(),
            outdated: false,
        }
    }

    fn partial(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(why) = self.incomplete {
            parts.push(format!("reading stopped at {why}"));
        }
        if self.left_out > 0 {
            parts.push(format!("{} scrolled-out elements left out", self.left_out));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    fn age(&self) -> String {
        match self.at.elapsed().as_secs() {
            0 => "from just now".to_string(),
            s @ 1..=119 => format!("from {s} s ago"),
            s => format!("from {} min ago", s / 60),
        }
    }
}

/// The query of a `desktop_snapshot` call. Blank means none: some models fill in every parameter.
pub(super) fn query_of(args: &Value) -> Result<Option<&str>> {
    match args.get("query") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(q)) => Ok(Some(q.trim()).filter(|q| !q.is_empty())),
        Some(_) => bail!("`query` must be a string of words to look for"),
    }
}

fn search_opts(args: &Value, query: &str) -> SearchOpts {
    let text = |p: &str| args.pointer(p).and_then(Value::as_str).map(str::to_string);
    let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
    let max_tokens = args.get("max_tokens").and_then(Value::as_u64);
    SearchOpts {
        query: query.to_string(),
        role: text("/filter/role"),
        name: text("/filter/name"),
        root: text("/root"),
        interactive_only: flag("interactive_only"),
        coords: flag("coords"),
        verbose: text("/text_format").as_deref() == Some("verbose"),
        // Its own budget says how much the agent wants to read.
        max_hits: if max_tokens.is_some() {
            0
        } else {
            DEFAULT_MAX_HITS
        },
        max_tokens: max_tokens.map_or(DEFAULT_MAX_TOKENS, |v| v.min(100_000) as usize),
    }
}

impl ClientSession {
    /// The app may have changed since the last read: the next search reads it again.
    pub(super) fn outdate_last_read(&mut self, tool: &str) {
        if super::is_mutating_tool(tool)
            || matches!(tool, "desktop_wait" | "desktop_request_screen")
        {
            self.force_reread();
        }
    }

    pub(super) fn force_reread(&mut self) {
        if let Some(r) = &mut self.last_read {
            r.outdated = true;
        }
    }

    /// Why the last read can't be searched for `key`, if so.
    fn reread_reason(
        &self,
        key: &str,
        window: Option<&WindowInfo>,
        fresh: bool,
    ) -> Option<&'static str> {
        let Some(last) = self
            .last_read
            .as_ref()
            .filter(|_| self.window_key.as_deref() == Some(key) && !self.elements.is_empty())
        else {
            return Some("there was no snapshot of this window to search");
        };
        if fresh {
            Some("fresh")
        } else if last.outdated {
            Some("input or a wait came after the last one")
        } else if window.is_some_and(|w| w.title != last.title) {
            Some("the window's title changed since the last one")
        } else {
            None
        }
    }

    /// Read the window for a search, scrolled-out parts included. The diff baseline stays, unless
    /// element IDs start over (then a diff would compare different elements).
    async fn read_for_search(
        &mut self,
        key: &str,
        window: Option<&WindowInfo>,
        window_arg: Option<&str>,
        root: &mut Option<String>,
    ) -> Result<bool> {
        let changed = self.window_key.as_deref() != Some(key);
        let root_node = root
            .as_deref()
            .and_then(|r| self.elements.get(r))
            .map(|e| (e.bus.clone(), e.path.clone()));
        let had_ids = !self.shown_ids.is_empty();
        let pinned = self.last_window_arg.take();
        let read = self.fresh_map_up_to(Some(key), SEARCH_MAX_ELEMENTS).await;
        self.last_window_arg = if changed && read.is_ok() {
            window_arg.filter(|w| *w != "all").map(str::to_string)
        } else {
            pinned
        };
        read?;
        if changed {
            self.window_class = window.map(|w| w.class.clone());
            self.prev_view = None;
            self.hidden_text = None;
        }
        if let (Some(r), Some((bus, path))) = (root.as_mut(), root_node) {
            let now = self
                .elements
                .elements()
                .iter()
                .find(|e| e.bus == bus && e.path == path);
            *r = now
                .ok_or_else(|| {
                    anyhow!("Unknown element: root `{r}` is no longer in the window (search without `root`)")
                })?
                .id
                .clone();
        }
        Ok(had_ids && !changed && self.shown_ids.is_empty())
    }

    pub(super) async fn tool_search(
        &mut self,
        args: &Value,
        query: &str,
        prefetched_windows: Option<Vec<WindowInfo>>,
    ) -> Result<Vec<Value>> {
        if self.daemon.vision_only() {
            bail!(
                "vision-only mode: `query` is not available (there is no accessibility tree to search). Use the screenshot of a plain desktop_snapshot, or desktop_ocr"
            );
        }
        let windows = match prefetched_windows {
            Some(ws) => ws,
            None => self.daemon.backend.list_windows().await?,
        };
        let window_arg = args.get("window_id").and_then(Value::as_str);
        // Without `window_id`: the window of the last snapshot, which need not be the focused one.
        let own_key = self
            .window_key
            .clone()
            .filter(|k| window_arg.is_none() && (k == "all" || windows.iter().any(|w| w.id == *k)));
        let window = pick_window(&windows, own_key.as_deref().or(window_arg))?;
        let key = window
            .as_ref()
            .map_or_else(|| "all".to_string(), |w| w.id.clone());

        let mut opts = search_opts(args, query);
        if let Some(root) = &opts.root
            && (self.window_key.as_deref() != Some(key.as_str())
                || self.elements.get(root).is_none())
        {
            bail!(
                "Unknown element: unknown or stale root `{root}` in this window (run `desktop_snapshot` first)"
            );
        }

        let fresh = args.get("fresh").and_then(Value::as_bool).unwrap_or(false);
        let mut why = self.reread_reason(&key, window.as_ref(), fresh);
        let mut ids_reset = false;
        if why.is_some() {
            ids_reset = self
                .read_for_search(&key, window.as_ref(), window_arg, &mut opts.root)
                .await?;
        }
        let mut found = self.run_search(&opts)?;
        let mut failed = None;
        // A plain snapshot holds 200 elements and nothing that is scrolled out. Rather than report
        // "not there" from that, look at the rest.
        if found.total == 0
            && why.is_none()
            && self
                .last_read
                .as_ref()
                .is_some_and(|r| r.improvable && r.partial().is_some())
        {
            match self
                .read_for_search(&key, window.as_ref(), window_arg, &mut opts.root)
                .await
            {
                Ok(reset) => {
                    ids_reset = reset;
                    why = Some("not in the last snapshot, which was partial");
                    found = self.run_search(&opts)?;
                }
                Err(e) => failed = Some(format!("{e:#}")),
            }
        }

        let mut body = match &window {
            Some(w) => format!("Window: [{}] {} ({})\n", w.class, w.title, w.id),
            None => "Window: all registered apps\n".to_string(),
        };
        let asked = format!("{:?}", words(query).join(" "));
        let _ = match found.total {
            0 => write!(body, "Nothing matches {asked}"),
            1 => write!(body, "1 match for {asked}"),
            n => write!(body, "{n} matches for {asked}"),
        };
        let n = self.elements.len();
        let last = self.last_read.as_ref();
        let _ = match why {
            Some(why) => writeln!(body, " in a new read of the window ({n} elements; {why})"),
            None => writeln!(
                body,
                " in the snapshot {} ({n} elements; fresh:true reads the window again)",
                last.map(LastRead::age).unwrap_or_default()
            ),
        };
        if let Some(e) = failed {
            let _ = writeln!(body, "(reading the whole window failed: {e})");
        }
        match last.and_then(LastRead::partial) {
            Some(p) => {
                let _ = writeln!(
                    body,
                    "(only part of the window was searched: {p}{})",
                    if found.total > 0 && last.is_some_and(|r| r.improvable) {
                        "; fresh:true searches the rest"
                    } else if found.total == 0 {
                        "; what you look for may still be there"
                    } else {
                        ""
                    }
                );
            }
            None if found.total == 0 => body.push_str(
                "(the whole window was searched; closed menus and dropdowns don't list their items)\n",
            ),
            None => {}
        }
        if ids_reset {
            body.push_str("(element IDs started over: earlier IDs are no longer valid)\n");
        }
        if args.get("include_screenshot").and_then(Value::as_bool) == Some(true) {
            body.push_str("(a query answers in text only: no screenshot)\n");
        }
        if let Some(dialog) = &found.behind_dialog {
            let _ = writeln!(
                body,
                "(the dialog {dialog:?} is open: matches behind it may not react until it is closed)"
            );
        }
        if !found.closest.is_empty() {
            let _ = writeln!(body, "Closest:\n{}", found.closest.join("\n"));
        }
        if !found.text.is_empty() {
            let _ = write!(body, "\n{}", found.text);
        }
        if found.total > found.shown {
            let _ = writeln!(
                body,
                "… {} more (add a word, filter.role or root; a larger max_tokens lists more)",
                found.total - found.shown
            );
        }
        Ok(text_content(body))
    }

    fn run_search(&self, opts: &SearchOpts) -> Result<Found> {
        search(&self.elements, opts).ok_or_else(|| {
            anyhow!("Unknown element: unknown or stale root (run `desktop_snapshot`)")
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Result;
    use async_trait::async_trait;
    use image::RgbImage;
    use serde_json::json;

    use super::super::SharedDaemon;
    use super::*;
    use crate::a11y::element_map::{ElementMap, UiElement};
    use crate::backends::CompositorBackend;
    use crate::types::Rect;

    struct TwoWindows(Arc<std::sync::Mutex<String>>);

    #[async_trait]
    impl CompositorBackend for TwoWindows {
        fn name(&self) -> &'static str {
            "two"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            let win = |id: &str, class: &str, title: &str, focused| WindowInfo {
                id: id.into(),
                class: class.into(),
                title: title.into(),
                workspace: "1".into(),
                rect: Rect::new(0, 0, 800, 600),
                focused,
                pid: None,
            };
            Ok(vec![
                win("0x1", "shop", &self.0.lock().unwrap(), false),
                win("0x2", "mail", "Inbox", true),
            ])
        }
        async fn focus_window(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn capture_screen(&self, _r: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 800, 600))
        }
    }

    fn el(role: &str, name: &str, path: &str) -> UiElement {
        UiElement {
            bus: ":1.1".into(),
            path: path.into(),
            role: role.into(),
            name: name.into(),
            enabled: true,
            ..Default::default()
        }
    }

    fn page(names: &[&str]) -> ElementMap {
        ElementMap::from_elements(
            names
                .iter()
                .map(|n| el("push button", n, &format!("/{n}")))
                .collect(),
        )
    }

    /// A session, its window title, and the reads the fake window gives in turn.
    fn session(
        tag: &str,
        reads: Vec<ElementMap>,
    ) -> (ClientSession, Arc<std::sync::Mutex<String>>) {
        let title = Arc::new(std::sync::Mutex::new("Orders".to_string()));
        let dir = std::env::temp_dir().join(format!("ldm-search-{}-{tag}", std::process::id()));
        let daemon =
            SharedDaemon::with_state_dir(Box::new(TwoWindows(Arc::clone(&title))), false, dir);
        daemon.set_fake_walks(reads);
        (ClientSession::new(daemon, "t"), title)
    }

    async fn snap(s: &mut ClientSession, args: Value) -> String {
        call(s, "desktop_snapshot", args).await
    }

    async fn call(s: &mut ClientSession, tool: &str, args: Value) -> String {
        let r = s
            .handle_request(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .await
            .unwrap();
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn a_query_searches_the_last_snapshot_without_reading_again() {
        let (mut s, _) = session("cached", vec![page(&["Save", "Open"]), page(&["Changed"])]);
        snap(&mut s, json!({ "window_id": "0x1" })).await;
        s.last_read.as_mut().unwrap().at -= Duration::from_secs(12);
        // Without `window_id` it is still the snapshot's window, not the focused one.
        let t = snap(&mut s, json!({ "query": "open" })).await;
        assert!(t.starts_with("Window: [shop] Orders (0x1)\n"), "{t}");
        assert!(
            t.contains("1 match for \"open\" in the snapshot from 12 s ago (2 elements;"),
            "{t}"
        );
        assert!(t.ends_with("\ne2 btn Open\n"), "{t}");
        let t = snap(&mut s, json!({ "query": "changed" })).await;
        assert!(
            t.contains("Nothing matches") && t.contains("whole window was searched"),
            "{t}"
        );
        let t = snap(&mut s, json!({ "query": "changed", "fresh": true })).await;
        assert!(
            t.contains("in a new read") && t.contains("btn Changed"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn another_window_or_none_is_read_first() {
        let (mut s, _) = session(
            "window",
            vec![page(&["Save"]), page(&["Reply"]), page(&["Save"])],
        );
        let t = snap(&mut s, json!({ "query": "save", "window_id": "shop" })).await;
        assert!(
            t.contains("no snapshot of this window") && t.contains("btn Save"),
            "{t}"
        );
        let t = snap(&mut s, json!({ "query": "reply", "window_id": "mail" })).await;
        assert!(t.contains("[mail]") && t.contains("btn Reply"), "{t}");
        // IDs started over with the other window: no diff against the first one's.
        let t = snap(&mut s, json!({ "window_id": "shop" })).await;
        assert!(!t.contains("Δ") && t.contains("e1 btn Save"), "{t}");
    }

    #[tokio::test]
    async fn outdated_snapshots_are_not_searched() {
        let (mut s, title) = session(
            "stale",
            vec![page(&["Send"]), page(&["Sent"]), page(&["Done"])],
        );
        snap(&mut s, json!({ "window_id": "0x1" })).await;
        call(&mut s, "desktop_wait", json!({ "ms": 1 })).await;
        let t = snap(&mut s, json!({ "query": "sen" })).await;
        assert!(
            t.contains("input or a wait came after") && t.contains("btn Sent"),
            "{t}"
        );
        *title.lock().unwrap() = "Receipt".into();
        let t = snap(&mut s, json!({ "query": "done" })).await;
        assert!(t.contains("title changed") && t.contains("btn Done"), "{t}");
        s.outdate_last_read("desktop_get_text");
        assert!(!s.last_read.as_ref().unwrap().outdated);
        s.outdate_last_read("desktop_press");
        assert!(s.last_read.as_ref().unwrap().outdated);
    }

    #[tokio::test]
    async fn a_partial_snapshot_is_completed_before_saying_not_there() {
        let (mut s, _) = session("partial", vec![page(&["Top"]), page(&["Top", "Bottom"])]);
        snap(&mut s, json!({ "window_id": "0x1" })).await;
        s.last_read.as_mut().unwrap().left_out = 7;
        let t = snap(&mut s, json!({ "query": "top" })).await;
        assert!(
            t.contains("7 scrolled-out elements left out; fresh:true searches the rest"),
            "{t}"
        );
        let t = snap(&mut s, json!({ "query": "bottom" })).await;
        assert!(
            t.contains("which was partial") && t.contains("btn Bottom"),
            "{t}"
        );
        // The fullest read there is: looking again would only cost time.
        s.last_read.as_mut().unwrap().incomplete = Some("its element limit");
        let t = snap(&mut s, json!({ "query": "nowhere" })).await;
        assert!(
            t.contains("in the snapshot from") && t.contains("may still be there"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn a_search_leaves_the_diff_baseline_alone_and_its_ids_work() {
        let (mut s, _) = session(
            "diff",
            vec![
                page(&["Save", "Open"]),
                page(&["Save", "Open", "New"]),
                page(&["Save", "Open", "New"]),
            ],
        );
        snap(&mut s, json!({ "window_id": "0x1", "max_tokens": 3 })).await;
        assert!(!s.shown_ids.contains("e2"));
        snap(&mut s, json!({ "query": "open" })).await;
        assert!(s.shown_ids.contains("e2"));
        snap(&mut s, json!({ "query": "new", "fresh": true })).await;
        assert!(s.shown_ids.contains("e3"));
        assert_eq!(s.prev_view.as_ref().unwrap().lines.len(), 1);
        s.prev_view = None;
        snap(&mut s, json!({ "window_id": "0x1" })).await;
        snap(&mut s, json!({ "query": "zzz", "fresh": true })).await;
        let t = snap(&mut s, json!({ "window_id": "0x1", "mode": "diff" })).await;
        assert!(t.contains("no changes (=3 unchanged)"), "{t}");
    }

    #[tokio::test]
    async fn roots_follow_their_element_or_are_refused() {
        let list = el("list item", "Fruit", "/f");
        let mut apple = el("link", "Apple", "/a");
        apple.parent = Some(0);
        let first = ElementMap::from_elements(vec![list, apple, el("link", "Apple pie", "/p")]);
        let (mut s, _) = session("root", vec![first, page(&["Apple"])]);
        snap(&mut s, json!({ "window_id": "0x1" })).await;
        let t = snap(&mut s, json!({ "query": "apple", "root": "e1" })).await;
        assert!(t.contains("1 match") && t.contains("  e2 lnk Apple"), "{t}");
        let t = snap(
            &mut s,
            json!({ "query": "apple", "root": "e1", "fresh": true }),
        )
        .await;
        assert!(t.starts_with("Unknown element:"), "{t}");
        let t = snap(&mut s, json!({ "query": "apple", "root": "e77" })).await;
        assert!(t.starts_with("Unknown element:"), "{t}");
        let t = snap(
            &mut s,
            json!({ "query": "x", "root": "e1", "window_id": "mail" }),
        )
        .await;
        assert!(t.starts_with("Unknown element:"), "{t}");
    }

    #[tokio::test]
    async fn blank_queries_list_as_usual_and_vision_only_says_why_not() {
        let (mut s, _) = session("blank", vec![page(&["Save"])]);
        let t = snap(&mut s, json!({ "window_id": "0x1", "query": " " })).await;
        assert!(t.contains("AT-SPI2:") && t.contains("btn Save"), "{t}");
        let t = snap(&mut s, json!({ "query": 5 })).await;
        assert!(t.contains("must be a string"), "{t}");
        s.daemon.set_vision_only(true);
        let t = snap(&mut s, json!({ "query": "save" })).await;
        assert!(t.starts_with("vision-only mode: `query`"), "{t}");
    }

    #[tokio::test]
    async fn a_query_on_a_large_page_costs_a_fraction_of_its_list() {
        let mut els = vec![el("heading", "Results", "/h")];
        els[0].rect = Rect::new(0, 0, 800, 30);
        for i in 0..300i32 {
            let row = els.len();
            let mut add = |role: &str, name: String, parent, x| {
                let mut e = el(role, &name, &format!("/{i}/{x}"));
                e.parent = parent;
                e.rect = Rect::new(x, 40 + i * 60, 90, 20);
                els.push(e);
            };
            add("list item", format!("Desk lamp model {i}"), None, 0);
            add(
                "link",
                format!("Desk lamp model {i}, brass"),
                Some(row),
                100,
            );
            add("label", format!("€{}.90", 20 + i), Some(row), 200);
            add("label", format!("{} reviews", i * 3), Some(row), 300);
            add("push button", "Add to basket".into(), Some(row), 400);
        }
        let map = ElementMap::from_elements(els);
        assert_eq!(map.len(), 1501);
        let (mut s, _) = session("large", vec![map]);
        let normal = snap(&mut s, json!({ "window_id": "0x1" })).await;
        assert!(normal.contains("find one with `query`"));
        let all = snap(
            &mut s,
            json!({ "window_id": "0x1", "max_tokens": 0, "mode": "full" }),
        )
        .await;
        let one = snap(&mut s, json!({ "query": "€232.90 basket" })).await;
        let many = snap(&mut s, json!({ "query": "€" })).await;
        println!(
            "large page bytes: default={} unlimited={} query(2 hits)={} query(20 of 300)={}\n{one}\n{many}",
            normal.len(),
            all.len(),
            one.len(),
            many.len()
        );
        assert!(
            one.contains("2 matches") && one.contains("btn \"Add to basket\""),
            "{one}"
        );
        assert!(
            many.contains("300 matches") && many.contains("… 280 more"),
            "{many}"
        );
        assert!(one.len() * 10 < normal.len() && many.len() * 2 < normal.len());
    }
}
