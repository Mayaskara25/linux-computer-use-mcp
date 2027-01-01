//! `desktop_batch` lanes: background steps on several windows at the same time.
//!
//! Every lane runs in its own short-lived [`ClientSession`], all polled by the call's own task: if
//! the call is dropped, so is every lane. Each step takes its app's turn and shared access to the
//! input lock for itself, so real input of other sessions gets its chance between steps.

use std::fmt::Write as _;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use super::input_access::{AppKey, InputAccess};
use super::targets::{Condition, NameTarget};
use super::{
    ClientSession, EXPECT_DEFAULT_TIMEOUT_MS, MAX_BATCH_ACTIONS, element_ids_in, is_mutating_call,
    journal, parse_observe_mode, parse_settle_mode, pick_window, target_window_block_reason,
};
use crate::a11y::element_map::{ElementMap, IdRegistry, role_abbrev};
use crate::activity;
use crate::types::WindowInfo;

const MIN_LANES: usize = 2;
const MAX_LANES: usize = 6;
const MAX_LANE_STEPS: usize = 100;
/// Token budget of a lane's observation when there is no earlier view to compare with.
pub(super) const FIRST_VIEW_TOKENS: usize = 400;

/// Whether `desktop_batch` arguments ask for lanes.
pub(super) fn requested(args: &Value) -> bool {
    args.get("lanes").is_some_and(|v| !v.is_null())
}

/// The caller's element IDs for a lane's window.
#[derive(Clone, Default)]
struct Ids {
    elements: ElementMap,
    ids: IdRegistry,
    shown: std::collections::HashSet<String>,
}

/// What makes a session a lane.
pub(super) struct Lane {
    pub(super) window: String,
    ids: Ids,
    /// This lane's view of the window becomes the caller's afterwards, so its IDs may be shown.
    home: bool,
    /// Its input actions and when they started, for the caller's journal.
    pub(super) actions: Vec<(tokio::time::Instant, journal::Entry)>,
}

struct Plan {
    window: WindowInfo,
    actions: Vec<Value>,
}

/// Poll `futures` on the current task until all are done.
async fn run_together<T>(mut futures: Vec<Pin<Box<dyn Future<Output = T> + Send + '_>>>) -> Vec<T> {
    let mut done: Vec<Option<T>> = futures.iter().map(|_| None).collect();
    poll_fn(|cx| {
        for (f, out) in futures.iter_mut().zip(&mut done) {
            if out.is_none()
                && let Poll::Ready(v) = f.as_mut().poll(cx)
            {
                *out = Some(v);
            }
        }
        if done.iter().all(Option::is_some) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    done.into_iter().flatten().collect()
}

/// Remove the element IDs of `elements` from tool output: `e5 btn Save` -> `btn Save`.
fn strip_ids(text: &str, elements: &ElementMap) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for id in element_ids_in(text) {
        let start = id.as_ptr() as usize - text.as_ptr() as usize;
        let rest = &text[start + id.len()..];
        let is_id = (text[..start].ends_with('(') && rest.starts_with(')'))
            || elements.get(id).is_some_and(|e| {
                rest.strip_prefix(' ').is_some_and(|r| {
                    r.starts_with(role_abbrev(&e.role)) || r.starts_with(e.role.as_str())
                })
            });
        if is_id {
            out.push_str(&text[at..start]);
            at = start + id.len() + usize::from(rest.starts_with(' '));
        }
    }
    out.push_str(&text[at..]);
    out
}

fn given<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.get(key).filter(|v| !v.is_null())
}

impl ClientSession {
    /// Check every lane before any of them runs.
    fn plan_lanes(&self, args: &Value, windows: &[WindowInfo]) -> Result<Vec<Plan>> {
        if given(args, "actions").is_some() {
            bail!("Give either `actions` or `lanes`, not both");
        }
        let lanes = args
            .get("lanes")
            .and_then(Value::as_array)
            .filter(|l| (MIN_LANES..=MAX_LANES).contains(&l.len()))
            .ok_or_else(|| {
                anyhow!(
                    "`lanes` must be an array of {MIN_LANES}-{MAX_LANES} {{window_id, actions}}"
                )
            })?;
        let mut plans = Vec::with_capacity(lanes.len());
        let mut total = 0;
        for (i, lane) in lanes.iter().enumerate() {
            let n = i + 1;
            let spec = lane
                .get("window_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "all")
                .ok_or_else(|| anyhow!("lane {n}: missing string `window_id`"))?;
            let window = pick_window(windows, Some(spec))
                .map_err(|e| anyhow!("lane {n}: {e:#}"))?
                .ok_or_else(|| anyhow!("lane {n}: no window matched `{spec}`"))?;
            let steps = lane
                .get("actions")
                .and_then(Value::as_array)
                .filter(|a| (1..=MAX_BATCH_ACTIONS).contains(&a.len()))
                .ok_or_else(|| {
                    anyhow!("lane {n}: `actions` must contain 1-{MAX_BATCH_ACTIONS} entries")
                })?;
            total += steps.len();
            let actions = steps
                .iter()
                .enumerate()
                .map(|(s, step)| {
                    self.plan_step(step, &window, windows)
                        .map_err(|e| anyhow!("lane {n}, action {}: {e:#}", s + 1))
                })
                .collect::<Result<Vec<_>>>()?;
            plans.push(Plan { window, actions });
        }
        if total > MAX_LANE_STEPS {
            bail!("`lanes` may contain at most {MAX_LANE_STEPS} actions in total (got {total})");
        }
        Ok(plans)
    }

    /// Check one step and return it with the lane's defaults filled in.
    fn plan_step(
        &self,
        step: &Value,
        window: &WindowInfo,
        windows: &[WindowInfo],
    ) -> Result<Value> {
        let tool = step.get("tool").and_then(Value::as_str).unwrap_or("");
        let acts = matches!(tool, "desktop_press" | "desktop_type" | "desktop_focus");
        let fills = tool == "desktop_fill";
        if !acts
            && !fills
            && !matches!(
                tool,
                "desktop_wait"
                    | "desktop_wait_for"
                    | "desktop_get_text"
                    | "desktop_window"
                    | "desktop_tab"
                    | "desktop_terminal"
            )
        {
            bail!(
                "`{tool}` is not available in lanes (background only: desktop_press, desktop_type, desktop_focus with an element, desktop_fill, desktop_window, desktop_tab, desktop_terminal, desktop_wait, desktop_wait_for, desktop_get_text)"
            );
        }
        let mut args = match step.get("args") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => bail!("`args` must be a JSON object"),
        };
        if let Some(expect) = given(step, "expect") {
            Condition::parse(expect, EXPECT_DEFAULT_TIMEOUT_MS)
                .map_err(|e| anyhow!("invalid `expect`: {e:#}"))?;
        }
        if tool == "desktop_tab" {
            let named = given(&args, "window_id").and_then(Value::as_str);
            if let Some(spec) = named
                && pick_window(windows, Some(spec))
                    .ok()
                    .flatten()
                    .is_none_or(|w| w.id != window.id)
            {
                bail!("window `{spec}` is not the lane's; give it its own lane");
            }
            args["window_id"] = json!(window.id);
            super::tab::check_args(&args)?;
        }
        if matches!(tool, "desktop_window" | "desktop_terminal") {
            if let Some(spec) = given(&args, "window_id") {
                let named = spec
                    .as_str()
                    .and_then(|s| pick_window(windows, Some(s)).ok()?);
                if named.is_none_or(|w| w.id != window.id) {
                    bail!("a lane may only use its own window");
                }
            }
            args["window_id"] = json!(window.id);
        }
        if acts {
            match given(&args, "pointer") {
                None | Some(Value::Bool(false)) => args["pointer"] = json!(false),
                _ => bail!("lanes are background only: `pointer` must be false or left out"),
            }
        }
        if acts || tool == "desktop_get_text" {
            let target = given(&args, "target");
            match (given(&args, "element_id"), target) {
                (Some(_), Some(_)) => bail!("Give either `target` or `element_id`, not both"),
                (None, None) => bail!(
                    "`{tool}` needs an `element_id` or `target` in a lane (no coordinates, no window focus)"
                ),
                (Some(id), None) => {
                    let id = id
                        .as_str()
                        .ok_or_else(|| anyhow!("`element_id` must be a string"))?;
                    if self.window_key.as_deref() != Some(window.id.as_str())
                        || self.elements.get(id).is_none()
                    {
                        bail!(
                            "Unknown element: `{id}` is not from this session's latest snapshot of the lane's window; use a `target` name, or snapshot that window first"
                        );
                    }
                    self.check_shown_id(&args)?;
                }
                (None, Some(t)) => {
                    NameTarget::parse(t)?;
                }
            }
            // The step's window is the lane's; a window named again must be of the same app.
            let obj = args.as_object_mut().expect("args object");
            let named = [obj.remove("window_id"), obj.remove("window")];
            let named = named
                .iter()
                .flatten()
                .chain(obj.get("target").and_then(|t| t.get("window")))
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty());
            for spec in named {
                let other = pick_window(windows, Some(spec)).ok().flatten();
                if spec == "all" || other.is_some_and(|w| AppKey::of(&w) != AppKey::of(window)) {
                    bail!("window `{spec}` is not of the lane's app; give it its own lane");
                }
            }
        }
        if fills {
            // The step's window is the lane's.
            let named = given(&args, "window_id").and_then(Value::as_str);
            if let Some(spec) = named
                && pick_window(windows, Some(spec))
                    .ok()
                    .flatten()
                    .is_none_or(|w| w.id != window.id)
            {
                bail!("window `{spec}` is not the lane's; give it its own lane");
            }
            args["window_id"] = json!(window.id);
            super::fill::check_args(&args)?;
        }
        if tool == "desktop_type" && !args.get("text").is_some_and(Value::is_string) {
            bail!("Missing required string `text`");
        }
        if tool == "desktop_wait_for" {
            Condition::parse(&args, 0)?;
        }
        let scoped = given(&args, "window").is_some();
        if let Some(t) = args.get_mut("target").and_then(Value::as_object_mut)
            && tool != "desktop_tab"
            && !scoped
            && t.get("window")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            t.insert("window".into(), json!(window.id));
        }
        let mut step = step.clone();
        step["args"] = args;
        Ok(step)
    }

    pub(super) async fn tool_lanes(&mut self, args: &Value) -> Result<Vec<Value>> {
        parse_observe_mode(args)?;
        parse_settle_mode(args)?;
        if self.daemon.vision_only() {
            bail!("vision-only mode: `lanes` need the accessibility tree. No input was sent");
        }
        let windows = self.daemon.backend.list_windows().await?;
        let plans = self.plan_lanes(args, &windows)?;
        let is_action = |a: &Value| {
            let tool = a.get("tool").and_then(Value::as_str).unwrap_or("");
            is_mutating_call(tool, a.get("args").unwrap_or(&Value::Null))
        };
        // Each step checks these again; a call that cannot do anything should say so at once.
        if plans.iter().any(|p| p.actions.iter().any(is_action)) {
            self.daemon.require_writable("desktop_batch").await?;
        }
        let allowed = self.daemon.allowed_workspaces();
        for p in plans.iter().filter(|p| p.actions.iter().any(is_action)) {
            if let Some(why) = target_window_block_reason(&allowed, &windows, Some(&p.window.id)) {
                bail!("{why}");
            }
        }

        let home = plans
            .iter()
            .position(|p| self.window_key.as_deref() == Some(p.window.id.as_str()));
        if home.is_some_and(|h| plans[h].actions.iter().any(is_action)) {
            self.journal_baseline();
        }
        // Before they run: the call may be dropped halfway.
        self.force_reread();
        let lanes = plans.iter().enumerate().map(|(i, p)| {
            let session = self.lane_session(&p.window, home == Some(i));
            Box::pin(session.run_lane(i + 1, p, args))
                as Pin<Box<dyn Future<Output = (String, bool, ClientSession)> + Send>>
        });
        let done = run_together(lanes.collect()).await;

        let mut text = String::new();
        let mut failed = 0;
        let mut actions = Vec::new();
        for (i, (report, ok, mut session)) in done.into_iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&report);
            failed += usize::from(!ok);
            let lane = session.lane.as_mut().expect("lane session");
            actions.extend(
                std::mem::take(&mut lane.actions)
                    .into_iter()
                    .map(|(at, e)| (at, i + 1, e)),
            );
            if home == Some(i) {
                self.take_view_of(&mut session);
            }
        }
        actions.sort_by_key(|(at, _, _)| *at);
        for (_, n, mut entry) in actions {
            entry.ask = format!("lane {n}: {}", entry.ask);
            entry.seq = self.journal.next_seq();
            self.journal.push(entry);
        }
        if failed > 0 {
            bail!("{failed} of {} lanes failed\n{text}", plans.len());
        }
        Ok(vec![json!({ "type": "text", "text": text })])
    }

    /// The session of one lane. Only the lane at `home` hands its view of the window back.
    fn lane_session(&self, window: &WindowInfo, home: bool) -> ClientSession {
        let mut s =
            ClientSession::ephemeral(Arc::clone(&self.daemon), self.session_id, &self.client_name);
        let ids = if self.window_key.as_deref() == Some(window.id.as_str()) {
            Ids {
                elements: self.elements.clone(),
                ids: self.ids.clone(),
                shown: self.shown_ids.clone(),
            }
        } else {
            Ids::default()
        };
        if home {
            s.prev_view = self.prev_view.clone();
            s.hidden_text = self.hidden_text.clone();
            s.last_shot = self.last_shot;
            s.last_frame_hash = self.last_frame_hash.clone();
        }
        s.window_class = Some(window.class.clone());
        s.client = self.client.clone();
        s.peer = self.peer;
        s.lane = Some(Lane {
            window: window.id.clone(),
            ids,
            home,
            actions: Vec::new(),
        });
        // Not a lease: every guard applies.
        s.in_screen_lease = false;
        s.back_to_lane_window();
        s
    }

    /// Make the lane's window the session's again, with the caller's IDs, after a condition or
    /// target looked at another one.
    pub(super) fn back_to_lane_window(&mut self) {
        let Some(lane) = &self.lane else {
            return;
        };
        if self.window_key.as_deref() != Some(lane.window.as_str()) {
            let ids = lane.ids.clone();
            self.elements = ids.elements;
            self.ids = ids.ids;
            self.shown_ids = ids.shown;
            self.window_key = Some(lane.window.clone());
        }
        self.last_window_arg = Some(lane.window.clone());
    }

    /// IDs only this lane's session knows would be other elements to the caller: leave them out.
    pub(super) fn without_foreign_ids(&self, text: &str) -> String {
        match &self.lane {
            Some(l) if !l.home || self.window_key.as_deref() != Some(l.window.as_str()) => {
                strip_ids(text, &self.elements)
            }
            _ => text.to_string(),
        }
    }

    /// Run one step of a lane: a background action when it is its app's turn, or a read.
    pub(super) async fn exec_lane_step(
        &mut self,
        tool: &str,
        args: &Value,
        activity: &mut Option<activity::ActivityGuard>,
    ) -> Result<Vec<Value>> {
        let daemon = Arc::clone(&self.daemon);
        let mut input = if is_mutating_call(tool, args) {
            let windows = daemon.backend.list_windows().await?;
            let id = self.lane.as_ref().map(|l| l.window.as_str());
            let window = windows
                .iter()
                .find(|w| Some(w.id.as_str()) == id)
                .ok_or_else(|| anyhow!("the lane's window is gone. No input was sent"))?;
            InputAccess::background(&daemon, window).await
        } else {
            InputAccess::none(&daemon)
        };
        self.exec_tool(tool, args, None, &mut input, Some(activity))
            .await
    }

    /// Run a lane and return its report, whether it succeeded, and its session.
    async fn run_lane(mut self, n: usize, plan: &Plan, args: &Value) -> (String, bool, Self) {
        let mut body = String::new();
        let ok = match self.run_steps(&plan.actions, args, None).await {
            Err(e) => {
                let _ = writeln!(body, "{e:#}");
                false
            }
            Ok(mut run) => {
                let ok = run.failure.is_none() && run.failed == 0;
                if let Some(why) = run.failure.take() {
                    let _ = writeln!(run.report, "{why}");
                }
                self.back_to_lane_window();
                let open = match self.daemon.backend.list_windows().await {
                    Ok(ws) => ws.iter().any(|w| w.id == plan.window.id),
                    Err(_) => true,
                };
                // `observe` would show the user's focused window instead of a closed one.
                if !open {
                    run.report.push_str("(the lane's window is closed)\n");
                } else if !run.stopped
                    && !super::tab::only_tab(&plan.actions)
                    && let Err(e) = self.observe_steps(&mut run, args).await
                {
                    let _ = writeln!(run.report, "observe failed: {e:#}");
                }
                body = self.without_foreign_ids(&run.report);
                if body.len() < run.report.len() {
                    body.push_str("(IDs left out: use names, or snapshot this window for IDs)\n");
                }
                ok
            }
        };
        if !body.ends_with('\n') {
            body.push('\n');
        }
        let report = format!(
            "lane {n} [{}] {}: {}\n{body}",
            plan.window.id,
            plan.window.class,
            if ok { "ok" } else { "FAILED" }
        );
        (report, ok, self)
    }

    /// Continue from the view a lane had of this session's window.
    fn take_view_of(&mut self, lane: &mut ClientSession) {
        if lane.window_key != self.window_key {
            return;
        }
        self.elements = std::mem::take(&mut lane.elements);
        self.ids = std::mem::take(&mut lane.ids);
        self.shown_ids = std::mem::take(&mut lane.shown_ids);
        // A shortened first view is no base for the next diff.
        if self.prev_view.is_some() {
            self.prev_view = lane.prev_view.take();
        }
        self.hidden_text = lane.hidden_text.take();
        self.last_shot = lane.last_shot;
        self.last_frame_hash = lane.last_frame_hash.take();
        self.last_window_arg = lane.last_window_arg.take();
    }
}
