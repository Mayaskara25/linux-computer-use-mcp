//! Name targets (`{"name","role","nth","exact"}`), the shared wait/expect condition engine and
//! `desktop_wait_for`. All of it reuses one fresh AT-SPI2 walk ([`ClientSession::fresh_map`]) and the
//! matching helpers in [`crate::a11y::element_map`]; there is no second walker.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::search::LastRead;
use super::{ClientSession, parse_observe_mode, pick_window};
use crate::a11y::DEFAULT_MAX_DEPTH;
use crate::a11y::element_map::{IdRegistry, NameQuery, UiElement};
use crate::types::WindowInfo;

const TARGET_DEFAULT_TIMEOUT_MS: u64 = 1500;
const TARGET_MAX_TIMEOUT_MS: u64 = 10_000;
const WAIT_DEFAULT_TIMEOUT_MS: u64 = 5000;
const WAIT_MAX_TIMEOUT_MS: u64 = 30_000;
const POLL_MS: u64 = 120;
const NAME_POLL_MS: u64 = 100;
const MAX_CANDIDATES: usize = 8;
/// Element cap of a name-target / wait walk (it also keeps off-screen page elements).
pub(super) const WALK_MAX_ELEMENTS: usize = 2000;
/// Same for a search. Walks go level by level, so a limit cuts off the buttons in the rows of a
/// long page first; the time limit of a walk still holds.
pub(super) const SEARCH_MAX_ELEMENTS: usize = 8000;

/// Parsed `target` object.
#[derive(Debug, Clone)]
pub(super) struct NameTarget {
    q: NameQuery,
    nth: Option<usize>,
    timeout_ms: u64,
    window: Option<String>,
    /// Text of a nearby element (e.g. the row's label): among several matches, the one closest
    /// to it wins (same row first).
    near: Option<String>,
}

impl NameTarget {
    pub(super) fn parse(v: &Value) -> Result<Self> {
        let obj = v.as_object().ok_or_else(|| {
            anyhow!("`target` must be an object like {{\"name\":\"Save\",\"role\":\"btn\"}}")
        })?;
        let str_of = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        };
        let (name, role) = (str_of("name"), str_of("role"));
        if name.is_none() && role.is_none() {
            bail!("`target` needs at least one of `name` or `role`");
        }
        Ok(Self {
            q: NameQuery {
                name: name.unwrap_or_default(),
                role,
                exact: obj.get("exact").and_then(Value::as_bool).unwrap_or(false),
            },
            nth: obj.get("nth").and_then(Value::as_u64).map(|n| n as usize),
            timeout_ms: obj
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(TARGET_DEFAULT_TIMEOUT_MS)
                .min(TARGET_MAX_TIMEOUT_MS),
            window: str_of("window"),
            near: str_of("near"),
        })
    }

    fn describe(&self) -> String {
        let mut s = String::new();
        if let Some(r) = &self.q.role {
            let _ = write!(s, "{r} ");
        }
        let _ = write!(
            s,
            "{:?}{}",
            self.q.name,
            if self.q.exact { " (exact)" } else { "" }
        );
        if let Some(n) = self.nth {
            let _ = write!(s, " #{n}");
        }
        if let Some(n) = &self.near {
            let _ = write!(s, " near {n:?}");
        }
        s
    }
}

/// Order `hits` by closeness to the elements whose name contains `near`: by rect (vertical
/// distance weighs 4x, so the same row wins) when both rects are known, else by position in the
/// walk. `None` when no element mentions `near`.
/// Hops between elements `a` and `b` through their lowest common ancestor (element parents),
/// when it is at most 3 hops above each; `None` otherwise.
fn tree_distance(all: &[UiElement], a: usize, b: usize) -> Option<usize> {
    const MAX_UP: usize = 3;
    let chain = |mut i: usize| {
        let mut out = vec![i];
        while out.len() <= MAX_UP {
            match all.get(i).and_then(|e| e.parent) {
                Some(p) => {
                    out.push(p);
                    i = p;
                }
                None => break,
            }
        }
        out
    };
    if a >= all.len() || b >= all.len() {
        return None;
    }
    let (ca, cb) = (chain(a), chain(b));
    ca.iter()
        .enumerate()
        .filter_map(|(da, x)| cb.iter().position(|y| y == x).map(|db| da + db))
        .min()
}

pub(super) fn order_by_near<'a>(
    all: &[UiElement],
    hits: &[&'a UiElement],
    near: &str,
) -> Option<Vec<&'a UiElement>> {
    let want = near.to_lowercase();
    let anchors: Vec<(usize, &UiElement)> = all
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.match_name().to_lowercase().contains(&want) && !hits.iter().any(|h| h.id == e.id)
        })
        .collect();
    if anchors.is_empty() {
        // Only the wanted elements themselves mention it (the text next to a label, both `txt`):
        // measure from those and list them last.
        let (own, others): (Vec<&UiElement>, Vec<&UiElement>) = hits
            .iter()
            .partition(|h| h.match_name().to_lowercase().contains(&want));
        if own.is_empty() || others.is_empty() {
            return (!own.is_empty()).then_some(own);
        }
        let mut ordered = order_by_near(all, &others, near)?;
        ordered.extend(own);
        return Some(ordered);
    }
    let pos = |id: &str| all.iter().position(|e| e.id == id).unwrap_or(usize::MAX);
    let cost = |h: &UiElement| -> u64 {
        anchors
            .iter()
            .map(|(ai, a)| {
                if h.rect.is_non_empty() && a.rect.is_non_empty() {
                    let (hx, hy) = h.rect.center();
                    let (ax, ay) = a.rect.center();
                    u64::from(hy.abs_diff(ay)) * 4 + u64::from(hx.abs_diff(ax))
                } else if let Some(d) = tree_distance(all, pos(&h.id), *ai) {
                    // Unknown geometry: the same row in the tree (the anchor is an ancestor,
                    // or they share one) beats walk order, which is breadth-first in live walks.
                    (d as u64).saturating_mul(10_000_000)
                } else {
                    // Walk order, scaled past any on-screen distance; on a tie the element
                    // after the anchor wins (a row's label precedes its buttons).
                    let p = pos(&h.id);
                    ((p.abs_diff(*ai) as u64) * 2 + u64::from(p < *ai)).saturating_mul(100_000)
                        + 1_000_000_000_000
                }
            })
            .min()
            .unwrap_or(u64::MAX)
    };
    let mut ordered = hits.to_vec();
    ordered.sort_by_key(|h| cost(h));
    Some(ordered)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Appears,
    Disappears,
    Enabled,
    Focused,
    Value,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Appears => "appears",
            State::Disappears => "disappears",
            State::Enabled => "enabled",
            State::Focused => "focused",
            State::Value => "value",
        }
    }
}

#[derive(Debug, Clone)]
enum Subject {
    Element(NameTarget),
    Window {
        class: Option<String>,
        title: Option<String>,
    },
}

/// A wait / expect condition (`desktop_wait_for` and batch `expect`).
#[derive(Debug, Clone)]
pub(super) struct Condition {
    subject: Subject,
    state: State,
    value: Option<String>,
    pub(super) timeout_ms: u64,
}

impl Condition {
    /// An element that should disappear: worth checking that it existed before the action.
    pub(super) fn is_element_disappears(&self) -> bool {
        matches!(
            (&self.subject, self.state),
            (Subject::Element(_), State::Disappears)
        )
    }

    /// Parse `{"target"|"window", "state", "value", "timeout_ms"}`; `default_timeout` applies
    /// when `timeout_ms` is absent.
    pub(super) fn parse(v: &Value, default_timeout: u64) -> Result<Self> {
        let state = match v.get("state").and_then(Value::as_str).unwrap_or("appears") {
            "appears" => State::Appears,
            "disappears" => State::Disappears,
            "enabled" => State::Enabled,
            "focused" => State::Focused,
            "value" => State::Value,
            other => bail!(
                "Invalid `state` `{other}` (use appears, disappears, enabled, focused or value)"
            ),
        };
        let subject = match (v.get("target"), v.get("window")) {
            (Some(t), None) => Subject::Element(NameTarget::parse(t)?),
            (None, Some(w)) => {
                let s = |k: &str| w.get(k).and_then(Value::as_str).map(str::to_string);
                let (class, title) = (s("class"), s("title"));
                if class.is_none() && title.is_none() {
                    bail!("`window` needs `class` or `title`");
                }
                if matches!(state, State::Enabled | State::Value) {
                    bail!("window conditions support only appears, disappears and focused");
                }
                Subject::Window { class, title }
            }
            // Both: the window scopes the element (an ID or title string, or {class|title}).
            (Some(t), Some(w)) => {
                let mut target = NameTarget::parse(t)?;
                if target.window.is_none() {
                    target.window = w
                        .as_str()
                        .or_else(|| w.get("title").and_then(Value::as_str))
                        .or_else(|| w.get("class").and_then(Value::as_str))
                        .map(str::to_string);
                }
                Subject::Element(target)
            }
            (None, None) => bail!("Provide `target` (an element) or `window`"),
        };
        let value = v.get("value").and_then(Value::as_str).map(str::to_string);
        if state == State::Value && value.is_none() {
            bail!("state `value` needs a `value` string");
        }
        Ok(Self {
            subject,
            state,
            value,
            timeout_ms: v
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(default_timeout)
                .min(WAIT_MAX_TIMEOUT_MS),
        })
    }

    /// Default an element condition's `window` to `window` when none was explicitly given
    /// (used so `expect` after a `pointer:false` step or `desktop_wait_for` on a pinned window
    /// inspects that window rather than jumping to the focused window).
    pub(super) fn with_default_window(mut self, window: Option<&str>) -> Self {
        if let Subject::Element(ref mut t) = self.subject
            && t.window.is_none()
        {
            t.window = window.map(str::to_string);
        }
        self
    }

    pub(super) fn describe(&self) -> String {
        let what = match &self.subject {
            Subject::Element(t) => t.describe(),
            Subject::Window { class, title } => {
                let mut s = String::from("window");
                if let Some(c) = class {
                    let _ = write!(s, " class~{c:?}");
                }
                if let Some(t) = title {
                    let _ = write!(s, " title~{t:?}");
                }
                s
            }
        };
        match &self.value {
            Some(v) => format!("{what} {} {v:?}", self.state.name()),
            None => format!("{what} {}", self.state.name()),
        }
    }
}

/// Outcome of [`ClientSession::wait_condition`].
#[derive(Debug)]
pub(super) struct WaitOutcome {
    pub(super) met: bool,
    pub(super) elapsed_ms: u128,
    pub(super) polls: u32,
    /// Last state seen (the satisfying state when `met`).
    pub(super) state: String,
}

fn window_matches(w: &WindowInfo, class: Option<&str>, title: Option<&str>) -> bool {
    let has = |hay: &str, needle: &str| {
        hay.to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
    };
    class.is_none_or(|c| has(&w.class, c)) && title.is_none_or(|t| has(&w.title, t))
}

/// Replace the first line of the first text block's tail with `note` appended to that line.
fn note_first_line(content: &mut [Value], note: &str) {
    if let Some(Value::String(t)) = content.first_mut().and_then(|c| c.get_mut("text")) {
        let end = t.find('\n').unwrap_or(t.len());
        t.insert_str(end, &format!(" [{note}]"));
    }
}

/// `(args key holding the target, element-id key it replaces)` pairs per tool.
fn target_keys(tool: &str) -> &'static [(&'static str, &'static str)] {
    match tool {
        "desktop_press"
        | "desktop_double_click"
        | "desktop_long_press"
        | "desktop_scroll"
        | "desktop_focus"
        | "desktop_type"
        | "desktop_get_text" => &[("target", "element_id")],
        "desktop_drag" => &[("from_target", "from_id"), ("to_target", "to_id")],
        _ => &[],
    }
}

/// A name target whose matches have different roles (Firefox's "History" menu and a page's
/// "History" link) is refused rather than guessed: pressing the wrong one acts on the wrong
/// thing. Matches sharing one role (nested duplicates) still resolve to the first.
fn ambiguity_error(target: &str, hits: &[&UiElement]) -> Option<String> {
    let first = hits.first()?;
    if hits.iter().all(|h| h.role == first.role) {
        return None;
    }
    let list: Vec<String> = hits
        .iter()
        .take(6)
        .map(|h| format!("{} {} {:?}", h.id, h.role, h.name))
        .collect();
    let more = if hits.len() > 6 { ", ..." } else { "" };
    Some(format!(
        "Target {target} is ambiguous ({} matches with different roles: {}{more}); add `role` or `nth`, or pass `element_id`. No input was sent",
        hits.len(),
        list.join(", ")
    ))
}

impl ClientSession {
    /// One FRESH walk of the scope (`window_spec`, else the focused window), committed to
    /// `self.elements` / `self.ids` so ids stay stable for the same bus+path, exactly as a
    /// `desktop_snapshot` would. The matcher then applies modal scoping via [`ElementMap::find`].
    pub(super) async fn fresh_map(&mut self, window_spec: Option<&str>) -> Result<()> {
        self.fresh_map_up_to(window_spec, WALK_MAX_ELEMENTS).await
    }

    pub(super) async fn fresh_map_up_to(
        &mut self,
        window_spec: Option<&str>,
        max_elements: usize,
    ) -> Result<()> {
        let windows = self.daemon.backend.list_windows().await?;
        let target = pick_window(&windows, window_spec)?;
        if window_spec.is_none() && target.is_none() {
            bail!("No focused window to search");
        }
        #[cfg(test)]
        let faked = self.daemon.pop_fake_walk();
        #[cfg(not(test))]
        let faked: Option<crate::a11y::element_map::ElementMap> = None;
        let mut page_nodes = None;
        let mut incomplete = None;
        let mut elements = match faked {
            Some(m) => m,
            None => {
                let a11y = self.daemon.ensure_a11y().await?;
                let snap = match a11y
                    .snapshot_window_opts(
                        target.as_ref(),
                        &windows,
                        max_elements,
                        DEFAULT_MAX_DEPTH,
                        true,
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(_) => {
                        self.daemon.invalidate_a11y().await;
                        self.daemon
                            .ensure_a11y()
                            .await?
                            .snapshot_window_opts(
                                target.as_ref(),
                                &windows,
                                max_elements,
                                DEFAULT_MAX_DEPTH,
                                true,
                            )
                            .await?
                    }
                };
                page_nodes = snap.page_nodes;
                incomplete = snap.incomplete;
                snap.elements
            }
        };
        if let Some(w) = target.as_ref()
            && !self.daemon.vision_only()
            && let Some(l) = self.labels_if_blind(w, &elements, page_nodes, None).await
        {
            elements = elements.with_labels(l.labels);
        }
        let key = target
            .as_ref()
            .map_or_else(|| "all".to_string(), |w| w.id.clone());
        let window_changed = self.window_key.as_deref() != Some(key.as_str());
        let mut next_ids = if window_changed {
            IdRegistry::default()
        } else {
            self.ids.clone()
        };
        let ids_reset = next_ids.assign(&mut elements);
        elements.set_read_at(super::window::app_rects(&windows, target.as_ref()));
        if window_changed {
            self.last_shot = None;
            self.last_frame_hash = None;
        }
        if ids_reset {
            self.prev_view = None;
        }
        if window_changed || ids_reset {
            self.shown_ids.clear();
        }
        self.window_key = Some(key);
        self.ids = next_ids;
        self.elements = elements;
        let mut read = LastRead::new(target.as_ref(), page_nodes, incomplete, None);
        read.improvable |= incomplete.is_some() && max_elements < SEARCH_MAX_ELEMENTS;
        self.last_read = Some(read);
        self.last_window_arg = window_spec.map(str::to_string);
        Ok(())
    }

    /// Resolve a name target to `(element id, note)`; retries until the target's timeout.
    #[cfg(test)]
    pub(super) async fn resolve_name_target(&mut self, spec: &Value) -> Result<(String, String)> {
        self.resolve_name_target_in(spec, None).await
    }

    /// Like [`Self::resolve_name_target`], searching `default_window` when the target names no
    /// `window` (the focused window when both are absent).
    pub(super) async fn resolve_name_target_in(
        &mut self,
        spec: &Value,
        default_window: Option<&str>,
    ) -> Result<(String, String)> {
        let mut t = NameTarget::parse(spec)?;
        // A dialog the same app opened as its own window (and focused) is searched too when the
        // target is not in the default window.
        let mut dialog_window: Option<String> = None;
        if t.window.is_none() {
            t.window = default_window.map(str::to_string);
            if let Some(def) = default_window
                && let Ok(ws) = self.daemon.backend.list_windows().await
            {
                let pid_of = |id: &str| ws.iter().find(|w| w.id == id).and_then(|w| w.pid);
                dialog_window = ws
                    .iter()
                    .find(|w| w.focused && w.id != def && w.pid.is_some() && w.pid == pid_of(def))
                    .map(|w| w.id.clone());
            }
        }
        let start = Instant::now();
        let deadline = start + Duration::from_millis(t.timeout_ms);
        let want = t.nth.unwrap_or(0);
        let mut last_err: Option<String>;
        loop {
            match self.fresh_map(t.window.as_deref()).await {
                Ok(()) => {
                    last_err = None;
                    let mut hits = self.elements.find(&t.q);
                    let mut near_used = false;
                    if let Some(near) = &t.near
                        && hits.len() > 1
                    {
                        match order_by_near(self.elements.elements(), &hits, near) {
                            Some(ordered) => {
                                hits = ordered;
                                near_used = true;
                            }
                            None => bail!(
                                "Target {}: no element mentions {near:?}, so `near` cannot pick among {} matches. No input was sent",
                                t.describe(),
                                hits.len()
                            ),
                        }
                    }
                    if t.nth.is_none()
                        && !near_used
                        && let Some(msg) = ambiguity_error(&t.describe(), &hits)
                    {
                        bail!(msg);
                    }
                    // Pages keep hidden twins of a control (YouTube's upload dialog has a second
                    // "Next" that does nothing): try the on-screen, enabled matches first. The
                    // order is otherwise kept, so `nth` counts the usable ones first.
                    let usable = |e: &UiElement| {
                        e.enabled && !e.offscreen && e.rect.width > 1 && e.rect.height > 1
                    };
                    let n_usable = hits.iter().filter(|e| usable(e)).count();
                    if hits.len() > 1 && !near_used && n_usable > 0 && n_usable < hits.len() {
                        let (mut first, rest): (Vec<_>, Vec<_>) =
                            hits.into_iter().partition(|e| usable(e));
                        first.extend(rest);
                        hits = first;
                    }
                    if let Some(el) = hits.get(want) {
                        let note = if near_used {
                            format!("target {}: closest of {} matches", t.describe(), hits.len())
                        } else if hits.len() > 1 && t.nth.is_none() && n_usable == 1 {
                            format!(
                                "target {}: matched {}; used the only one on screen and enabled",
                                t.describe(),
                                hits.len()
                            )
                        } else if hits.len() > 1 && t.nth.is_none() {
                            format!(
                                "target {}: matched {}; used first (add `near` with text on the same row to pick another)",
                                t.describe(),
                                hits.len()
                            )
                        } else if hits.len() > 1 {
                            format!("target {}: matched {}", t.describe(), hits.len())
                        } else {
                            String::new()
                        };
                        return Ok((el.id.clone(), note));
                    }
                }
                Err(e) => last_err = Some(format!("{e:#}")),
            }
            if let Some(dialog) = dialog_window.as_deref()
                && self.fresh_map(Some(dialog)).await.is_ok()
            {
                let hits = self.elements.find(&t.q);
                if let Some(el) = hits.get(want) {
                    let note = format!(
                        "target {}: found in the app's focused window {dialog}",
                        t.describe()
                    );
                    return Ok((el.id.clone(), note));
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(NAME_POLL_MS)).await;
        }
        let waited = start.elapsed().as_millis();
        if let Some(e) = last_err {
            bail!(
                "Could not resolve target {} within {waited}ms: walk failed: {e}",
                t.describe()
            );
        }
        let hits = self.elements.find(&t.q).len();
        let mut msg = if hits > 0 {
            format!(
                "Target {} has only {hits} match(es); nth={want} is out of range (waited {waited}ms)",
                t.describe()
            )
        } else {
            let scope = match t.window.as_deref() {
                Some(w) => format!("window {w}"),
                None => "the focused window".to_string(),
            };
            format!(
                "No element matched target {} in {scope} (waited {waited}ms)",
                t.describe()
            )
        };
        let cands = self.elements.near_candidates(&t.q, MAX_CANDIDATES);
        let dropdowns: Vec<&str> = self
            .elements
            .elements()
            .iter()
            .filter(|e| {
                e.role == "combo box" && e.value.as_deref().is_none_or(|v| !v.contains("://"))
            })
            .map(|e| e.name.as_str())
            .take(3)
            .collect();
        if hits == 0 && !dropdowns.is_empty() {
            let _ = write!(
                msg,
                "; options of a closed dropdown are not listed: to pick one, desktop_type its name into the dropdown ({}); this works in the background, no focus needed",
                dropdowns.join(", ")
            );
        }
        if self.elements.is_empty() {
            let gecko = match t.window.as_deref() {
                Some(w) => self
                    .daemon
                    .backend
                    .list_windows()
                    .await
                    .ok()
                    .and_then(|ws| ws.into_iter().find(|x| x.id == w))
                    .is_some_and(|x| super::is_gecko_class(&x.class)),
                None => false,
            };
            msg.push_str("; the window has no accessibility tree");
            if gecko {
                let _ = write!(msg, ". {}", super::GECKO_NO_TREE);
            } else {
                msg.push_str(" (desktop_snapshot it for a hint)");
            }
        } else if cands.is_empty() {
            msg.push_str("; no similar elements in scope (try desktop_snapshot)");
        } else {
            let _ = write!(msg, "; candidates: {}", cands.join(", "));
        }
        bail!("{msg}")
    }

    /// If `args` carries name targets for `tool`, resolve them (fresh walk each) and return a copy
    /// of the args with the matching element ids filled in, plus notes for the result text.
    /// Returns `None` (the untouched element-id fast path) when there are none.
    pub(super) async fn resolve_args_targets(
        &mut self,
        tool: &str,
        args: &Value,
    ) -> Result<Option<(Value, Vec<String>)>> {
        if tool == "desktop_fill" {
            return Ok(Some((self.resolve_fill(args).await?, Vec::new())));
        }
        let mut out: Option<(Value, Vec<String>)> = None;
        // Background input acts on the window of the session's snapshot (PROTOCOL §3), so a name
        // target without `window` searches that window, not whatever happens to be focused.
        // Likewise, read-only `desktop_get_text` stays on an explicitly pinned snapshot window
        // (`last_window_arg`) instead of jumping to the focused window and clobbering `window_key`.
        // Background and auto input (the default) act on the window of the session's snapshot
        // (PROTOCOL §3), so a name target without `window` searches that window, not whatever
        // happens to be focused (searching the focused terminal found nothing). Only explicit real
        // input (`pointer: true`) searches the focused window. Read-only `desktop_get_text` stays
        // on an explicitly pinned snapshot window (`last_window_arg`) instead of jumping to the
        // focused window and clobbering `window_key`.
        // A window the call names itself comes first: before any snapshot, a press naming
        // `window_id` searched the focused terminal instead.
        let named_window = args
            .get("window_id")
            .or_else(|| args.get("window"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "all")
            .map(str::to_string);
        let default_window = if let Some(w) = named_window {
            Some(w)
        } else if args.get("pointer").and_then(Value::as_bool) == Some(true) {
            None
        } else if tool == "desktop_get_text" {
            self.last_window_arg.clone().filter(|k| k != "all")
        } else {
            match self.window_key.clone().filter(|k| k != "all") {
                // A closed window cannot be searched: fall back to the focused one.
                Some(k) => self
                    .daemon
                    .backend
                    .list_windows()
                    .await
                    .ok()
                    .filter(|ws| ws.iter().any(|w| w.id == k))
                    .map(|_| k),
                None => None,
            }
        };
        for (tkey, idkey) in target_keys(tool) {
            let Some(spec) = args.get(*tkey).filter(|v| !v.is_null()) else {
                continue;
            };
            if args.get(*idkey).is_some_and(|v| !v.is_null()) {
                bail!("Give either `{tkey}` or `{idkey}`, not both");
            }
            let (id, note) = self
                .resolve_name_target_in(spec, default_window.as_deref())
                .await?;
            let (a, notes) = out.get_or_insert_with(|| (args.clone(), Vec::new()));
            let obj = a.as_object_mut().expect("args object");
            obj.remove(*tkey);
            obj.insert((*idkey).to_string(), json!(id));
            if !note.is_empty() {
                notes.push(note);
            }
        }
        Ok(out)
    }

    /// Attach name-target notes to the first line of a tool result.
    pub(super) fn apply_target_notes(content: &mut [Value], notes: &[String]) {
        if !notes.is_empty() {
            note_first_line(content, &notes.join("; "));
        }
    }

    /// Evaluate `c` once. Never fails: problems become part of the returned state text.
    pub(super) async fn check_condition(&mut self, c: &Condition) -> (bool, String) {
        match &c.subject {
            Subject::Window { class, title } => {
                let windows = match self.daemon.backend.list_windows().await {
                    Ok(w) => w,
                    Err(e) => return (false, format!("window list failed: {e:#}")),
                };
                let hits: Vec<&WindowInfo> = windows
                    .iter()
                    .filter(|w| window_matches(w, class.as_deref(), title.as_deref()))
                    .collect();
                let state = if hits.is_empty() {
                    format!("no matching window ({} open)", windows.len())
                } else {
                    let list: Vec<String> = hits
                        .iter()
                        .map(|w| {
                            format!(
                                "[{}] {:?}{}",
                                w.class,
                                w.title,
                                if w.focused { " (focused)" } else { "" }
                            )
                        })
                        .collect();
                    format!("{} match: {}", hits.len(), list.join(", "))
                };
                let met = match c.state {
                    State::Appears => !hits.is_empty(),
                    State::Disappears => hits.is_empty(),
                    State::Focused => hits.iter().any(|w| w.focused),
                    State::Enabled | State::Value => false,
                };
                (met, state)
            }
            Subject::Element(t) => {
                if let Err(e) = self.fresh_map(t.window.as_deref()).await {
                    return (false, format!("walk failed: {e:#}"));
                }
                let hits = self.elements.find(&t.q);
                let el = hits.get(t.nth.unwrap_or(0));
                let state = match el {
                    Some(e) => format!(
                        "{} {:?} enabled={} focused={} value={:?}",
                        crate::a11y::element_map::role_abbrev(&e.role),
                        e.name,
                        e.enabled,
                        e.focused,
                        e.value.as_deref().unwrap_or("")
                    ),
                    None => {
                        let cands = self.elements.near_candidates(&t.q, 5);
                        if cands.is_empty() {
                            "no match".to_string()
                        } else {
                            format!("no match; nearby: {}", cands.join(", "))
                        }
                    }
                };
                let met = match (c.state, el) {
                    (State::Appears, e) => e.is_some(),
                    (State::Disappears, e) => e.is_none(),
                    (State::Enabled, Some(e)) => e.enabled,
                    (State::Focused, Some(e)) => e.focused,
                    (State::Value, Some(e)) => e
                        .value
                        .as_deref()
                        .is_some_and(|v| v.contains(c.value.as_deref().unwrap_or(""))),
                    (_, None) => false,
                };
                (met, state)
            }
        }
    }

    /// Poll `c` every ~120 ms until it holds or `timeout_ms` elapses (always checks once).
    pub(super) async fn wait_condition(&mut self, c: &Condition, timeout_ms: u64) -> WaitOutcome {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms);
        let mut polls = 0;
        loop {
            let (met, state) = self.check_condition(c).await;
            polls += 1;
            if met || Instant::now() >= deadline {
                return WaitOutcome {
                    met,
                    elapsed_ms: start.elapsed().as_millis(),
                    polls,
                    state,
                };
            }
            tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
        }
    }

    pub(super) async fn tool_wait_for(&mut self, args: &Value) -> Result<Vec<Value>> {
        let pinned = self.last_window_arg.clone().filter(|w| w != "all");
        let c =
            Condition::parse(args, WAIT_DEFAULT_TIMEOUT_MS)?.with_default_window(pinned.as_deref());
        // Validate `observe` up front so a bad value fails before waiting.
        parse_observe_mode(args)?;
        let out = self.wait_condition(&c, c.timeout_ms).await;
        if !out.met {
            bail!(
                "Timed out after {}ms waiting for {}; last state: {}",
                out.elapsed_ms,
                c.describe(),
                out.state
            );
        }
        // The observation is appended by `dispatch_inner` (outside batches).
        Ok(vec![json!({
            "type": "text",
            "text": format!(
                "Condition met after {}ms ({} poll(s)): {} -> {}",
                out.elapsed_ms,
                out.polls,
                c.describe(),
                out.state
            )
        })])
    }
}

#[cfg(test)]
mod ambiguity_tests {
    use super::*;

    fn el(id: &str, role: &str) -> UiElement {
        UiElement {
            id: id.into(),
            role: role.into(),
            name: "History".into(),
            ..Default::default()
        }
    }

    #[test]
    fn mixed_roles_are_refused_same_role_duplicates_are_not() {
        let (menu, a, item) = (el("e13", "menu"), el("e23", "link"), el("e35", "link"));
        let msg = ambiguity_error("\"History\"", &[&menu, &a, &item]).unwrap();
        assert!(
            msg.contains("e13 menu") && msg.contains("e23 link"),
            "{msg}"
        );
        assert!(msg.contains("No input was sent"), "{msg}");
        assert!(ambiguity_error("\"History\"", &[&a, &item]).is_none());
        assert!(ambiguity_error("\"History\"", &[&a]).is_none());
    }

    fn at(id: &str, role: &str, name: &str, y: i32) -> UiElement {
        UiElement {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            rect: crate::types::Rect::new(40, y, 100, 30),
            ..Default::default()
        }
    }

    #[test]
    fn wait_condition_takes_a_target_scoped_by_a_window() {
        let c = Condition::parse(
            &serde_json::json!({"target": {"name": "INV-207"}, "window": "0xb"}),
            1000,
        )
        .unwrap();
        assert!(matches!(&c.subject, Subject::Element(t) if t.window.as_deref() == Some("0xb")));
        let c = Condition::parse(
            &serde_json::json!({"target": {"name": "x"}, "window": {"title": "Account"}}),
            1000,
        )
        .unwrap();
        assert!(
            matches!(&c.subject, Subject::Element(t) if t.window.as_deref() == Some("Account"))
        );
        assert!(Condition::parse(&serde_json::json!({}), 1000).is_err());
    }

    #[test]
    fn near_picks_the_match_on_the_anchor_row() {
        // 3 rows: label + Details button each; the page lies far below the viewport.
        let all = vec![
            at("e1", "table cell", "Order #4820", 4778),
            at("e2", "push button", "Details", 4778),
            at("e3", "table cell", "Order #4821", 4816),
            at("e4", "push button", "Details", 4816),
            at("e5", "table cell", "Order #4822", 4854),
            at("e6", "push button", "Details", 4854),
        ];
        let hits: Vec<&UiElement> = all.iter().filter(|e| e.name == "Details").collect();
        let ordered = order_by_near(&all, &hits, "order #4821").unwrap();
        assert_eq!(ordered[0].id, "e4");
        assert!(order_by_near(&all, &hits, "Order #9999").is_none());
        // The anchor is itself one of the matches (a text next to a text): it comes last.
        let texts = vec![
            at("t1", "label", "Order #4820", 4778),
            at("t2", "label", "Lost", 4778),
            at("t3", "label", "Order #4821", 4816),
            at("t4", "label", "Shipped", 4816),
        ];
        let hits: Vec<&UiElement> = texts.iter().collect();
        let ordered = order_by_near(&texts, &hits, "Order #4821").unwrap();
        assert_eq!(ordered[0].id, "t4");
        assert_eq!(ordered.last().unwrap().id, "t3");
        // Unknown geometry (hidden workspace): walk order decides.
        let mut flat = all.clone();
        for e in &mut flat {
            e.rect = crate::types::Rect::new(-1, -1, 0, 0);
        }
        let hits: Vec<&UiElement> = flat.iter().filter(|e| e.name == "Details").collect();
        assert_eq!(order_by_near(&flat, &hits, "#4822").unwrap()[0].id, "e6");

        // Live (breadth-first) walk of a scrolled list: every row first, then their buttons, so
        // walk order misleads; the row being the button's parent decides.
        let mut bfs: Vec<UiElement> = (0..3)
            .map(|i| at(&format!("r{i}"), "list item", &format!("Order #482{i}"), 0))
            .chain((0..3).map(|i| at(&format!("b{i}"), "push button", "Details", 0)))
            .collect();
        for (i, e) in bfs.iter_mut().enumerate() {
            e.rect = crate::types::Rect::default();
            if i >= 3 {
                e.parent = Some(i - 3);
            }
        }
        let hits: Vec<&UiElement> = bfs.iter().filter(|e| e.name == "Details").collect();
        assert_eq!(order_by_near(&bfs, &hits, "#4821").unwrap()[0].id, "b1");
    }
}
