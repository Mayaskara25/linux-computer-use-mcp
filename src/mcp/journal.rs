//! Action journal: every input action of a session (what was asked, how it ran, the target's
//! state before it, the windows before it), so `desktop_review` can report in text what a task
//! actually did: each target's state now against before, windows that opened, closed or changed
//! title after which action, which window keys went to, and failures. A cheap check after a
//! multi-step task that also catches side effects a final screenshot would not show (a guessed
//! element ID that bookmarked the page; Ctrl+W delivered to a terminal the user switched to).

use std::collections::VecDeque;
use std::fmt::Write as _;

use serde_json::Value;

use crate::a11y::ElemBrief;
use crate::types::WindowInfo;

/// Entries kept per session (the oldest are dropped).
const MAX_ENTRIES: usize = 200;
/// Entries a review lists at most (the most recent).
const MAX_REVIEW: usize = 40;

/// The element an action was aimed at.
#[derive(Debug, Clone)]
pub(super) struct Target {
    pub role: String,
    pub name: String,
    pub bus: String,
    pub path: String,
}

/// A window as the journal remembers it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Win {
    pub id: String,
    pub class: String,
    pub title: String,
    pub focused: bool,
}

impl Win {
    pub fn from_info(w: &WindowInfo) -> Self {
        Self {
            id: w.id.clone(),
            class: w.class.clone(),
            title: w.title.clone(),
            focused: w.focused,
        }
    }

    fn label(&self) -> String {
        format!("`{}` {:?}", self.class, short(&self.title, 50))
    }
}

#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub seq: usize,
    pub tool: String,
    pub ask: String,
    pub target: Option<Target>,
    /// First line of the reply, or the error.
    pub outcome: Result<String, String>,
    pub before: Option<ElemBrief>,
    /// Windows just before the action (`None` when they could not be listed).
    pub windows: Option<Vec<Win>>,
    /// Optional extra per-step lines (used by `desktop_request_screen` leases).
    pub details: Vec<String>,
}

/// The session window's elements before the first action of a review period, so a review can
/// report what appeared inside the window (an in-page panel, a message) since then.
#[derive(Debug, Clone)]
pub(super) struct Baseline {
    pub window: String,
    pub first_seq: usize,
    pub keys: std::collections::HashSet<(String, String)>,
}

#[derive(Debug, Default)]
pub(super) struct Journal {
    entries: VecDeque<Entry>,
    next_seq: usize,
    /// Sequence number of the first entry not yet reviewed.
    reviewed_to: usize,
    pub baseline: Option<Baseline>,
    /// Whether this review period already carried the review hint.
    hinted: bool,
}

/// Input actions after which a reply suggests `desktop_review` (once per review period).
pub(super) const HINT_AFTER: usize = 3;
pub(super) const REVIEW_HINT: &str = "(3+ input actions since the last check: when the task is done, desktop_review lists what each one changed, as text)";

impl Journal {
    pub fn next_seq(&mut self) -> usize {
        self.next_seq += 1;
        self.next_seq
    }

    /// The sequence number the next recorded entry will get.
    pub fn upcoming_seq(&self) -> usize {
        self.next_seq + 1
    }

    /// Whether the reply to the action just pushed should carry the review hint (once per period).
    pub fn take_hint(&mut self) -> bool {
        if self.hinted || self.next_seq - self.reviewed_to < HINT_AFTER {
            return false;
        }
        self.hinted = true;
        true
    }

    pub fn push(&mut self, e: Entry) {
        if self.entries.len() == MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(e);
    }

    /// Entries to review (since the last review, or all), most recent `MAX_REVIEW`, and how many
    /// older ones were left out. Marks them reviewed.
    pub fn take_for_review(&mut self, all: bool) -> (Vec<Entry>, usize) {
        let from = if all { 0 } else { self.reviewed_to };
        let picked: Vec<Entry> = self
            .entries
            .iter()
            .filter(|e| e.seq > from)
            .cloned()
            .collect();
        self.reviewed_to = self.next_seq;
        self.hinted = false;
        let skipped = picked.len().saturating_sub(MAX_REVIEW);
        (picked.into_iter().skip(skipped).collect(), skipped)
    }
}

fn short(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        s
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn is_secret(role: &str) -> bool {
    role == "password text"
}

/// What the action asked for, in words.
pub(super) fn describe_ask(tool: &str, args: &Value, target: Option<&Target>) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str);
    let on = || match target {
        Some(t) => format!(
            "{} {:?}",
            crate::a11y::element_map::role_abbrev(&t.role),
            short(&t.name, 40)
        ),
        None => match (
            args.get("x").and_then(Value::as_i64),
            args.get("y").and_then(Value::as_i64),
        ) {
            (Some(x), Some(y)) => format!("({x}, {y})"),
            _ => "the focused window".to_string(),
        },
    };
    match tool {
        // Password fields are refused before anything is written; their values never get here.
        "desktop_fill" => {
            let fields: Vec<String> = args
                .get("fields")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|f| {
                    let label = f.get("name").or_else(|| f.get("near"));
                    let value = match f.get("value") {
                        Some(Value::String(v)) => format!("{:?}", short(v, 30)),
                        Some(v) => v.to_string(),
                        None => String::new(),
                    };
                    let label = label.and_then(Value::as_str).unwrap_or("?");
                    format!("{}={value}", short(label, 30))
                })
                .collect();
            let mut out = format!("fill {}", short(&fields.join(", "), 200));
            if let Some(button) = s("submit") {
                let _ = write!(out, ", then submit with {:?}", short(button, 30));
            }
            out
        }
        "desktop_press" | "desktop_double_click" | "desktop_long_press" => {
            let verb = match tool {
                "desktop_double_click" => "double-click",
                "desktop_long_press" => "long-press",
                _ => "press",
            };
            let mut out = format!("{verb} {}", on());
            if let Some(b) = s("button").filter(|b| *b != "left") {
                let _ = write!(out, " ({b} button)");
            }
            if let Some(a) = s("action") {
                let _ = write!(out, " (action `{a}`)");
            }
            out
        }
        "desktop_type" => {
            let text = s("text").unwrap_or("");
            let shown = if target.is_some_and(|t| is_secret(&t.role)) {
                format!("{} hidden chars", text.chars().count())
            } else {
                format!("{:?}", short(text, 40))
            };
            let mut out = format!("type {shown} into {}", on());
            if args.get("replace").and_then(Value::as_bool) == Some(true) {
                out.push_str(", replacing");
            }
            if args.get("submit").and_then(Value::as_bool) == Some(true) {
                out.push_str(", then submit");
            }
            out
        }
        // The text is left out: a refused one may be a password.
        "desktop_tab" => {
            let on = args
                .pointer("/target/name")
                .or_else(|| args.pointer("/target/near"))
                .and_then(Value::as_str)
                .map(|n| format!(" {:?}", short(n, 40)))
                .unwrap_or_default();
            let what = if args.get("text").is_some_and(|v| !v.is_null()) {
                format!("type into{on}")
            } else if args.get("press").and_then(Value::as_bool) == Some(true) {
                format!("press{on}")
            } else if s("key").is_some() {
                format!("key in the page{on}")
            } else {
                "read".to_string()
            };
            match s("key") {
                Some(key) => format!("tab: {what}, {}", short(key, 10)),
                None => format!("tab: {what}"),
            }
        }
        "desktop_terminal" => super::terminal::describe_ask(args),
        "desktop_window" => {
            let given: Vec<String> = ["x", "y", "width", "height"]
                .iter()
                .filter_map(|k| Some(format!("{k}={}", args.get(*k)?.as_i64()?)))
                .collect();
            let window = s("window_id").unwrap_or("?");
            format!(
                "move/resize window {:?} to {}",
                short(window, 40),
                given.join(" ")
            )
        }
        "desktop_hotkey" => {
            let keys: Vec<&str> = args
                .get("keys")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            format!("hotkey {}", keys.join("+"))
        }
        "desktop_scroll" => format!(
            "scroll {} at {}",
            args.get("dy").and_then(Value::as_i64).unwrap_or(0),
            on()
        ),
        "desktop_focus" => match s("window_id") {
            Some(w) => format!("focus window {w:?}"),
            None => format!("focus {}", on()),
        },
        "desktop_drag" => "drag".to_string(),
        other => format!("{} {}", other.trim_start_matches("desktop_"), on()),
    }
}

/// `before -> now` differences worth reporting, or the state that answers "did it take?".
fn state_line(
    tool: &str,
    before: Option<&ElemBrief>,
    now: Option<&ElemBrief>,
    role: &str,
) -> Option<String> {
    let Some(now) = now else {
        return Some("now: element gone (closed, replaced or navigated away)".to_string());
    };
    let mut parts = Vec::new();
    if let Some(b) = before
        && b.name != now.name
        && !now.name.is_empty()
    {
        parts.push(format!(
            "name now {:?} (was {:?})",
            short(&now.name, 50),
            short(&b.name, 50)
        ));
    }
    let text_now = now.text.as_deref().map(|t| short(t, 60));
    let text_before = before.and_then(|b| b.text.as_deref()).map(|t| short(t, 60));
    if !is_secret(role) && (tool == "desktop_type" || text_now != text_before) {
        match (&text_now, now.value) {
            (Some(t), _) => parts.push(format!("text {t:?}")),
            (None, Some(v)) => parts.push(format!("value {v}")),
            (None, None) => match &now.chosen {
                Some(c) => parts.push(format!("selected {c:?}")),
                None if tool == "desktop_type" => parts.push("no text".to_string()),
                None => {}
            },
        }
    } else if before.and_then(|b| b.value) != now.value
        && let Some(v) = now.value
    {
        parts.push(format!("value {v}"));
    }
    let flag = |on: bool, yes: &str, no: &str| if on { yes.to_string() } else { no.to_string() };
    if before.is_some_and(|b| b.checked != now.checked) || (tool == "desktop_press" && now.checked)
    {
        parts.push(flag(now.checked, "checked", "unchecked"));
    }
    if before.is_some_and(|b| b.selected != now.selected) {
        parts.push(flag(now.selected, "selected", "not selected"));
    }
    if before.is_some_and(|b| b.expanded != now.expanded)
        && let Some(e) = now.expanded
    {
        parts.push(flag(e, "expanded", "collapsed"));
    }
    (!parts.is_empty()).then(|| format!("now: {}", parts.join(", ")))
}

/// Window changes between two lists: opened, closed, retitled.
fn window_changes(before: &[Win], after: &[Win]) -> Vec<String> {
    let mut out = Vec::new();
    for w in after {
        match before.iter().find(|b| b.id == w.id) {
            None => out.push(format!("window opened {}", w.label())),
            Some(b) if b.title != w.title => out.push(format!(
                "`{}` title {:?} -> {:?}",
                w.class,
                short(&b.title, 40),
                short(&w.title, 40)
            )),
            _ => {}
        }
    }
    for b in before {
        if !after.iter().any(|w| w.id == b.id) {
            out.push(format!("window closed {}", b.label()));
        }
    }
    out
}

/// What appeared in the session window since the baseline, most telling roles first:
/// `(role, name)` pairs of the new elements.
pub(super) fn appeared_line(
    window_label: &str,
    first_seq: usize,
    new: &[(String, String)],
) -> Option<String> {
    if new.is_empty() {
        return None;
    }
    let rank = |role: &str| match role {
        "dialog" | "alert" | "notification" | "status bar" | "info bar" => 0,
        "heading" => 1,
        "menu" | "popup menu" | "menu item" => 2,
        "push button" | "button" | "toggle button" | "check box" | "entry" | "link" => 3,
        _ => 4,
    };
    let mut sorted: Vec<&(String, String)> =
        new.iter().filter(|(_, n)| !n.trim().is_empty()).collect();
    sorted.sort_by_key(|(r, _)| rank(r));
    let shown: Vec<String> = sorted
        .iter()
        .take(6)
        .map(|(r, n)| {
            format!(
                "{} {:?}",
                crate::a11y::element_map::role_abbrev(r),
                short(n, 50)
            )
        })
        .collect();
    if shown.is_empty() {
        return Some(format!(
            "new in {window_label} since #{first_seq}: {} unnamed element(s)",
            new.len()
        ));
    }
    let more = new.len().saturating_sub(shown.len());
    Some(format!(
        "new in {window_label} since #{first_seq}: {}{}",
        shown.join(", "),
        if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        }
    ))
}

/// Build a journal entry describing a finished `desktop_request_screen` request.
pub(super) fn entry_from_screen_request(
    snap: &super::screen_request::ScreenRequestSnapshot,
) -> Entry {
    use super::screen_request::RequestStatus;

    let ask = format!(
        "screen request {} on {}: {:?}",
        snap.request_id,
        snap.window_label,
        short(&snap.reason, 80)
    );
    let lease_part = snap
        .lease_ms
        .map_or_else(String::new, |ms| format!(" ({ms} ms lease)"));
    let outcome = match snap.status {
        RequestStatus::Done => Ok(format!("done{lease_part} — {}", snap.note)),
        RequestStatus::Ended => {
            if snap.end_reason.as_deref() == Some("agent finished") {
                Ok(format!("ended{lease_part} — {}", snap.note))
            } else {
                Err(format!("ended{lease_part} — {}", snap.note))
            }
        }
        RequestStatus::Cancelled => Ok(format!("cancelled — {}", snap.note)),
        RequestStatus::Denied => Err(format!("denied — {}", snap.note)),
        RequestStatus::Expired => Err(format!("expired — {}", snap.note)),
        RequestStatus::Aborted => Err(format!("aborted{lease_part} — {}", snap.note)),
        other => Ok(format!("{} — {}", other.as_str(), snap.note)),
    };
    let details = snap
        .results
        .iter()
        .map(|r| {
            if r.ok {
                format!(
                    "step {} ({}): {}",
                    r.step,
                    r.tool,
                    short(r.output.as_deref().unwrap_or("ok"), 100)
                )
            } else {
                format!(
                    "step {} ({}): FAILED: {}",
                    r.step,
                    r.tool,
                    short(r.error.as_deref().unwrap_or("error"), 120)
                )
            }
        })
        .collect();
    Entry {
        seq: 0,
        tool: "desktop_request_screen".to_string(),
        ask,
        target: None,
        outcome,
        before: None,
        windows: None,
        details,
    }
}

/// Render a review. `now_states[i]` is entry i's target state now (`None` = gone or no target);
/// `current` is the window list now.
pub(super) fn render(
    entries: &[Entry],
    skipped: usize,
    now_states: &[Option<Option<ElemBrief>>],
    current: Option<&[Win]>,
    appeared: Option<&str>,
) -> String {
    if entries.is_empty() {
        return "No input actions since the last review.".to_string();
    }
    let mut out = format!(
        "{} action(s) since the last review{}; compare them with what you meant to do:\n",
        entries.len(),
        if skipped > 0 {
            format!(" ({skipped} older ones not listed)")
        } else {
            String::new()
        }
    );
    let mut failures = 0;
    for (i, e) in entries.iter().enumerate() {
        let _ = write!(out, "#{} {}", e.seq, e.ask);
        match &e.outcome {
            Ok(first) => {
                let _ = write!(out, " — {}", short(first, 110));
            }
            Err(err) => {
                failures += 1;
                let _ = write!(out, " — FAILED: {}", short(err, 140));
            }
        }
        out.push('\n');
        // Keys go to whichever window has focus: say which one that was.
        if matches!(e.tool.as_str(), "desktop_hotkey" | "desktop_type")
            && e.target.is_none()
            && let Some(f) = e
                .windows
                .as_ref()
                .and_then(|ws| ws.iter().find(|w| w.focused))
        {
            let _ = writeln!(out, "   keys went to {}", f.label());
        }
        if e.outcome.is_ok()
            && let (Some(t), Some(Some(now_entry))) = (&e.target, now_states.get(i))
            && let Some(line) = state_line(&e.tool, e.before.as_ref(), now_entry.as_ref(), &t.role)
        {
            let _ = writeln!(out, "   {line}");
        } else if e.outcome.is_ok()
            && let (Some(t), Some(Some(None))) = (&e.target, now_states.get(i))
            && let Some(line) = state_line(&e.tool, e.before.as_ref(), None, &t.role)
        {
            let _ = writeln!(out, "   {line}");
        }
        let after = entries
            .get(i + 1)
            .and_then(|n| n.windows.as_deref())
            .or(current);
        if let (Some(before), Some(after)) = (e.windows.as_deref(), after) {
            let changes = window_changes(before, after);
            if !changes.is_empty() {
                let _ = writeln!(out, "   after it: {}", changes.join("; "));
            }
        }
        for detail in &e.details {
            let _ = writeln!(out, "   {detail}");
        }
    }
    if let Some(a) = appeared {
        let _ = writeln!(out, "{a}");
    }
    if failures > 0 {
        let _ = writeln!(out, "{failures} action(s) failed.");
    }
    out.push_str("Anything you did not intend (a wrong element, an unexpected window, keys sent to the wrong window) needs fixing before you report the task done.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn win(id: &str, class: &str, title: &str, focused: bool) -> Win {
        Win {
            id: id.into(),
            class: class.into(),
            title: title.into(),
            focused,
        }
    }

    fn brief(name: &str, text: Option<&str>) -> ElemBrief {
        ElemBrief {
            name: name.into(),
            text: text.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn review_shows_side_effects_targets_and_key_destinations() {
        let ff = win("0x1", "firefox", "Signup — Mozilla Firefox", false);
        let kitty = win("0x2", "kitty", "zsh", true);
        let t = |role: &str, name: &str| {
            Some(Target {
                role: role.into(),
                name: name.into(),
                bus: ":1.2".into(),
                path: "/x".into(),
            })
        };
        let entries = vec![
            Entry {
                seq: 1,
                tool: "desktop_type".into(),
                ask: describe_ask(
                    "desktop_type",
                    &json!({"text": "Priya Raman"}),
                    t("entry", "Full name").as_ref(),
                ),
                target: t("entry", "Full name"),
                outcome: Ok("Inserted 11 chars".into()),
                before: Some(brief("Full name", None)),
                windows: Some(vec![ff.clone(), kitty.clone()]),
                details: Vec::new(),
            },
            Entry {
                seq: 2,
                tool: "desktop_press".into(),
                ask: describe_ask(
                    "desktop_press",
                    &json!({}),
                    t("push button", "Bookmark this page").as_ref(),
                ),
                target: t("push button", "Bookmark this page"),
                outcome: Ok("Activated `Bookmark this page`".into()),
                before: Some(brief("Bookmark this page", None)),
                windows: Some(vec![ff.clone(), kitty.clone()]),
                details: Vec::new(),
            },
            Entry {
                seq: 3,
                tool: "desktop_hotkey".into(),
                ask: describe_ask("desktop_hotkey", &json!({"keys": ["ctrl", "w"]}), None),
                target: None,
                outcome: Ok("Pressed hotkey ctrl+w".into()),
                before: None,
                windows: Some(vec![
                    ff.clone(),
                    kitty.clone(),
                    win("0x3", "firefox", "Edit bookmark", false),
                ]),
                details: Vec::new(),
            },
            Entry {
                seq: 4,
                tool: "desktop_type".into(),
                ask: describe_ask(
                    "desktop_type",
                    &json!({"text": "hunter2"}),
                    t("password text", "Password").as_ref(),
                ),
                target: t("password text", "Password"),
                outcome: Err("pointer:false refused: password".into()),
                before: None,
                windows: None,
                details: Vec::new(),
            },
        ];
        let now = vec![
            Some(Some(brief("Full name", Some("Priya Raman")))),
            Some(Some(brief("Edit this bookmark", None))),
            None,
            Some(None),
        ];
        let r = render(&entries, 0, &now, Some(&[ff.clone(), kitty.clone()]), None);
        assert!(
            r.contains("#1 type \"Priya Raman\" into in \"Full name\""),
            "{r}"
        );
        assert!(r.contains("now: text \"Priya Raman\""), "{r}");
        assert!(
            r.contains("name now \"Edit this bookmark\" (was \"Bookmark this page\")"),
            "{r}"
        );
        assert!(
            r.contains("after it: window opened `firefox` \"Edit bookmark\""),
            "{r}"
        );
        assert!(r.contains("keys went to `kitty`"), "{r}");
        assert!(
            r.contains("FAILED") && r.contains("1 action(s) failed"),
            "{r}"
        );
        assert!(
            !r.contains("hunter2") && r.contains("7 hidden chars"),
            "{r}"
        );
    }

    #[test]
    fn journal_reviews_only_new_entries_unless_all() {
        let mut j = Journal::default();
        for _ in 0..3 {
            let seq = j.next_seq();
            j.push(Entry {
                seq,
                tool: "desktop_hotkey".into(),
                ask: "hotkey a".into(),
                target: None,
                outcome: Ok(String::new()),
                before: None,
                windows: None,
                details: Vec::new(),
            });
        }
        assert!(j.take_hint());
        assert!(!j.take_hint(), "once per review period");
        assert_eq!(j.take_for_review(false).0.len(), 3);
        assert!(!j.take_hint(), "reset by a review");
        assert_eq!(j.take_for_review(false).0.len(), 0);
        assert_eq!(j.take_for_review(true).0.len(), 3);
        assert_eq!(
            render(&[], 0, &[], None, None),
            "No input actions since the last review."
        );
        let a = appeared_line(
            "`firefox`",
            4,
            &[
                ("menu item".into(), "Bookmarks Toolbar".into()),
                ("heading".into(), "Add bookmark".into()),
                ("section".into(), String::new()),
            ],
        )
        .unwrap();
        assert!(
            a.starts_with(
                "new in `firefox` since #4: h \"Add bookmark\", mi \"Bookmarks Toolbar\""
            ),
            "{a}"
        );
    }
}
