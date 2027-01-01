//! `desktop_fill`: several fields of one window in one call. Everything is resolved first (any
//! problem and nothing is written), then written through AT-SPI only, then read back from the app.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::input_access::InputAccess;
use super::targets::order_by_near;
use super::{
    ClientSession, DEFAULT_BACKGROUND_SETTLE_MS, SharedDaemon, a11y_events, is_gecko_class,
    pick_window,
};
use crate::a11y::element_map::{ElementMap, NameQuery, UiElement, role_abbrev};
use crate::a11y::{FieldState, choose_press_action};
use crate::types::WindowInfo;

const MAX_FIELDS: usize = 30;
/// How long a missing field or button is looked for, as for a name `target`.
const FIND_TIMEOUT: Duration = Duration::from_millis(1500);
/// Shared by all fields: how long the app has to show what was written.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a check box gets before the next one is pressed (back-to-back actions get dropped).
const PRESS_TIMEOUT: Duration = Duration::from_millis(300);
const POLL: Duration = Duration::from_millis(60);
const SHOWN_CHARS: usize = 60;

pub(super) const TEXT_ROLES: &[&str] = &[
    "entry",
    "password text",
    "spin button",
    "combo box",
    "autocomplete",
    "editbar",
    "date editor",
];
const CHECK_ROLES: &[&str] = &["check box", "radio button", "toggle button", "switch"];

#[derive(Debug, Clone, PartialEq)]
enum Want {
    /// A text field's text, or a dropdown's option.
    Text(String),
    Check(bool),
}

impl Want {
    fn roles(&self) -> &'static [&'static str] {
        match self {
            Want::Text(_) => TEXT_ROLES,
            Want::Check(_) => CHECK_ROLES,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Field {
    name: String,
    role: Option<String>,
    near: Option<String>,
    nth: Option<usize>,
    want: Want,
}

impl Field {
    pub(super) fn new(
        name: String,
        role: Option<String>,
        near: Option<String>,
        nth: Option<usize>,
    ) -> Self {
        Self {
            name,
            role,
            near,
            nth,
            want: Want::Check(true),
        }
    }

    pub(super) fn label(&self) -> String {
        match (&self.near, self.name.is_empty()) {
            (Some(near), true) => format!("near {near:?}"),
            _ => format!("{:?}", self.name),
        }
    }
}

/// The fields and submit button of a call, checked before anything else happens.
pub(super) fn check_args(args: &Value) -> Result<(Vec<Field>, Option<String>)> {
    let list = args
        .get("fields")
        .and_then(Value::as_array)
        .filter(|f| (1..=MAX_FIELDS).contains(&f.len()))
        .ok_or_else(|| anyhow!("`fields` must be an array of 1-{MAX_FIELDS} {{name, value}}"))?;
    let mut fields = Vec::with_capacity(list.len());
    for (i, f) in list.iter().enumerate() {
        let text = |k: &str| {
            f.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let (name, near) = (text("name"), text("near"));
        if name.is_none() && near.is_none() {
            bail!("field {}: needs `name` (its label) or `near`", i + 1);
        }
        let want = match f.get("value") {
            Some(Value::String(s)) => Want::Text(s.clone()),
            Some(Value::Bool(b)) => Want::Check(*b),
            _ => bail!("field {}: `value` must be a string or a boolean", i + 1),
        };
        fields.push(Field {
            name: name.unwrap_or_default(),
            role: text("role"),
            near,
            nth: f.get("nth").and_then(Value::as_u64).map(|n| n as usize),
            want,
        });
    }
    let submit = match args.get("submit") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => bail!("`submit` must be a button's name"),
    };
    Ok((fields, submit))
}

/// The window `args.window_id` names.
pub(super) fn named_window(windows: &[WindowInfo], args: &Value) -> Result<WindowInfo> {
    let spec = args
        .get("window_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "all")
        .ok_or_else(|| anyhow!("Missing required string `window_id`"))?;
    pick_window(windows, Some(spec))?
        .ok_or_else(|| anyhow!("No window matched `{spec}`. No input was sent"))
}

/// A label without the decoration forms add to it.
fn plain(label: &str) -> String {
    label
        .trim()
        .trim_end_matches([':', '*', ' '])
        .to_lowercase()
}

pub(super) fn short(s: &str) -> String {
    let mut out: String = s.chars().take(SHOWN_CHARS).collect();
    if s.chars().count() > SHOWN_CHARS {
        out.push('…');
    }
    out
}

pub(super) enum Pick {
    Found(String),
    /// Not there (yet).
    Missing(String),
    /// Waiting would not help.
    Refused(String),
}

/// The one element of `map` that `field` means, among those of `roles`.
pub(super) fn pick(map: &ElementMap, field: &Field, roles: &[&str]) -> Pick {
    let q = NameQuery {
        name: field.name.clone(),
        role: field.role.clone(),
        exact: false,
    };
    let mut hits = map.find_where(&q, |e| roles.contains(&e.role.as_str()));
    if hits.is_empty() {
        return Pick::Missing(missing(map, field, &q, roles));
    }
    let want = plain(&field.name);
    if !want.is_empty() && hits.iter().any(|e| plain(e.match_name()) == want) {
        hits.retain(|e| plain(e.match_name()) == want);
    }
    if let Some(near) = &field.near {
        match order_by_near(map.elements(), &hits, near) {
            Some(ordered) => hits = ordered,
            None => return Pick::Missing(format!("no element mentions {near:?}")),
        }
    } else {
        // Pages keep hidden twins of a control: the usable ones count first.
        let usable =
            |e: &&UiElement| e.enabled && !e.offscreen && e.rect.width > 1 && e.rect.height > 1;
        let (mut first, rest): (Vec<_>, Vec<_>) = hits.into_iter().partition(usable);
        if field.nth.is_some() || first.is_empty() {
            first.extend(rest);
        }
        hits = first;
        if field.nth.is_none() && hits.len() > 1 {
            let list: Vec<String> = hits
                .iter()
                .take(4)
                .map(|e| format!("{} {:?}", role_abbrev(&e.role), e.name))
                .collect();
            return Pick::Refused(format!(
                "ambiguous, {} match ({}): add `near`, `nth`, `role` or the full name",
                hits.len(),
                list.join(", ")
            ));
        }
    }
    match hits.get(field.nth.unwrap_or(0)) {
        Some(e) => Pick::Found(e.id.clone()),
        None => Pick::Missing(format!("only {} match, `nth` is out of range", hits.len())),
    }
}

fn missing(map: &ElementMap, field: &Field, q: &NameQuery, roles: &[&str]) -> String {
    let others = map.find(q);
    if !field.name.is_empty()
        && let Some(e) = others.iter().find(|e| !roles.contains(&e.role.as_str()))
    {
        let want = plain(&field.name);
        if crate::a11y::element_map::is_text_role(&e.role) && plain(e.match_name()) == want {
            return format!(
                "no field is named that; there is a text {:?}: pass it as `near` instead of `name`",
                e.name
            );
        }
        let needs = if roles == TEXT_ROLES {
            "text"
        } else {
            "true/false"
        };
        return format!(
            "{} {:?} does not take a {needs} value",
            role_abbrev(&e.role),
            e.name
        );
    }
    let near: Vec<String> = map
        .elements()
        .iter()
        .filter(|e| roles.contains(&e.role.as_str()) && !e.name.is_empty())
        .take(8)
        .map(|e| format!("{} {:?}", role_abbrev(&e.role), e.name))
        .collect();
    if near.is_empty() {
        "not found".to_string()
    } else {
        format!("not found; the window has {}", near.join(", "))
    }
}

fn button(name: &str) -> Field {
    Field {
        name: name.to_string(),
        role: Some("btn".to_string()),
        near: None,
        nth: None,
        want: Want::Check(true),
    }
}

const BUTTON_ROLES: &[&str] = &["push button", "button", "push button menu"];

/// What was done about a field, before reading it back.
#[derive(Default)]
struct Written {
    /// It held the value already: nothing was sent.
    already: bool,
    /// The dropdown option the app was told to pick.
    option: Option<String>,
    /// Why nothing was written.
    error: Option<String>,
    /// What the field read as before.
    before: Option<FieldState>,
}

/// Whether reading `field` back as wanted proves anything in a hidden Firefox. Its values lag by
/// up to half a minute and nothing makes it refresh, so only a text that was seen to change counts:
/// a check box "already" right, pressed back and forth, or a number field can read as wanted and
/// be wrong.
fn seen_to_change(field: &Field, role: &str, written: &Written) -> bool {
    matches!(field.want, Want::Text(_))
        && role != "spin button"
        && written
            .before
            .as_ref()
            .is_some_and(|b| !holds(field, role, written, b))
}

const HIDDEN_FIREFOX: &str = "\nThis Firefox window is hidden and reports old values for up to half a minute: check what the page shows before writing anything again. Filling is reliable with the window visible.";

/// Whether the app holds what `field` asked for.
fn holds(field: &Field, role: &str, written: &Written, now: &FieldState) -> bool {
    match &field.want {
        Want::Check(on) => now.checked == *on,
        Want::Text(want) => {
            if let Some(option) = &written.option {
                return [&now.chosen, &now.text]
                    .into_iter()
                    .flatten()
                    .chain([&now.name])
                    .any(|h| h.trim().eq_ignore_ascii_case(option));
            }
            // A spin button's text can change before its value does.
            if role == "spin button"
                && let (Some(value), Ok(want)) = (now.value, want.trim().parse::<f64>())
            {
                return (value - want).abs() < 1e-9;
            }
            let lines = |s: &str| s.replace("\r\n", "\n");
            if role == "combo box" && now.text.is_none() {
                return [&now.chosen, &Some(now.name.clone())]
                    .into_iter()
                    .flatten()
                    .any(|h| h.trim().eq_ignore_ascii_case(want.trim()));
            }
            now.text.as_deref().is_some_and(|t| lines(t) == lines(want))
        }
    }
}

fn held(field: &Field, role: &str, now: &FieldState) -> String {
    match &field.want {
        Want::Check(on) => format!("is {}, not {on}", now.checked),
        Want::Text(want) => {
            let now = match (role, &now.chosen, &now.text, now.value) {
                ("spin button", _, _, Some(v)) => v.to_string(),
                ("combo box", Some(chosen), _, _) => chosen.clone(),
                ("combo box", None, None, _) => now.name.clone(),
                (_, _, text, _) => text.clone().unwrap_or_default(),
            };
            format!("holds {:?}, not {:?}", short(&now), short(want))
        }
    }
}

impl ClientSession {
    /// Find every field (and the submit button) in the window before anything is written, and
    /// return the arguments with their element IDs. Any problem refuses the whole call.
    pub(super) async fn resolve_fill(&mut self, args: &Value) -> Result<Value> {
        if self.daemon.vision_only() {
            bail!("vision-only mode: desktop_fill needs the accessibility tree. No input was sent");
        }
        let (fields, submit) = check_args(args)?;
        let windows = self.daemon.backend.list_windows().await?;
        let window = named_window(&windows, args)?.id;

        let deadline = Instant::now() + FIND_TIMEOUT;
        let (picks, button_pick) = loop {
            self.fresh_map(Some(&window)).await?;
            let picks: Vec<Pick> = fields
                .iter()
                .map(|f| pick(&self.elements, f, f.want.roles()))
                .collect();
            let button_pick = submit
                .as_deref()
                .map(|name| pick(&self.elements, &button(name), BUTTON_ROLES));
            let missing = picks
                .iter()
                .chain(&button_pick)
                .any(|p| matches!(p, Pick::Missing(_)));
            if !missing || Instant::now() >= deadline {
                break (picks, button_pick);
            }
            sleep(Duration::from_millis(100)).await;
        };

        let mut problems = Vec::new();
        let mut ids: Vec<String> = Vec::with_capacity(fields.len());
        for (i, (field, picked)) in fields.iter().zip(picks).enumerate() {
            let problem = match picked {
                Pick::Missing(why) | Pick::Refused(why) => Some(why),
                Pick::Found(id) => {
                    let same = ids.iter().position(|other| *other == id);
                    let problem = match same {
                        Some(j) => Some(format!("is the same element as field {}", j + 1)),
                        None => self.unfillable(field, &id).await,
                    };
                    ids.push(id);
                    problem
                }
            };
            if let Some(why) = problem {
                problems.push(format!("field {} {}: {why}", i + 1, field.label()));
                if ids.len() == i {
                    ids.push(String::new());
                }
            }
        }
        if let Some(Pick::Missing(why) | Pick::Refused(why)) = &button_pick {
            problems.push(format!("submit {:?}: {why}", submit.unwrap_or_default()));
        }
        if !problems.is_empty() {
            bail!(
                "Nothing was written: {} problem(s)\n{}",
                problems.len(),
                problems.join("\n")
            );
        }

        let mut out = args.clone();
        out["window_id"] = json!(window);
        for (i, id) in ids.into_iter().enumerate() {
            out["fields"][i]["element_id"] = json!(id);
        }
        Ok(out)
    }

    /// Why this element can't be given the field's value in the background, if so.
    async fn unfillable(&self, field: &Field, id: &str) -> Option<String> {
        let el = self.elements.get(id)?;
        if el.role == "password text" {
            return Some("is a password field: desktop_fill never writes or reads one".into());
        }
        if !el.enabled {
            return Some("is disabled".into());
        }
        if el.bus.is_empty() {
            return Some("has no accessibility object".into());
        }
        match &field.want {
            Want::Text(_) => {
                // Dropdowns are picked from, not written.
                if el.role == "combo box" {
                    return None;
                }
                let (editable, value) = self.daemon.writable_as(&el.bus, &el.path).await;
                (!editable && !(value && el.role == "spin button"))
                    .then(|| "can't be written in the background (no EditableText)".to_string())
            }
            Want::Check(on) => {
                if el.role == "radio button" && !*on {
                    return Some("a radio button can't be unchecked: set another one true".into());
                }
                let Some(now) = self.daemon.field_state(&el.bus, &el.path).await else {
                    return Some("can't be read".into());
                };
                if now.checked == *on {
                    return None;
                }
                let mut actions = self.daemon.element_actions(&el.bus, &el.path).await;
                if actions.is_empty() {
                    // Firefox answers the second query for elements outside the visible area.
                    sleep(Duration::from_millis(120)).await;
                    actions = self.daemon.element_actions(&el.bus, &el.path).await;
                }
                if !matches!(choose_press_action(&actions, None, None), Ok(Some(_))) {
                    return Some(
                        "has no background action (GTK4 check boxes have none): it needs a real click (desktop_request_screen); leave it out here"
                            .into(),
                    );
                }
                // Toggling it is a press: `--confirm-before` applies.
                if !self.in_screen_lease
                    && let Err(e) = self
                        .check_confirm_gate("desktop_press", &json!({ "element_id": id }), None)
                        .await
                {
                    return Some(format!("{e:#}"));
                }
                None
            }
        }
    }

    /// The guards of one more input inside a call that takes a while.
    async fn still_allowed(&self) -> Result<()> {
        if self.client_gone() {
            bail!("the client disconnected");
        }
        self.daemon.require_writable("desktop_fill").await?;
        self.check_target_window(None).await
    }

    async fn write_field(&mut self, field: &Field, el: &UiElement) -> Written {
        let (bus, path) = (el.bus.clone(), el.path.clone());
        let mut out = Written {
            before: self.daemon.field_state(&bus, &path).await,
            ..Written::default()
        };
        match &field.want {
            Want::Check(on) => {
                if out.before.as_ref().is_some_and(|s| s.checked == *on) {
                    out.already = true;
                    return out;
                }
                match self
                    .daemon
                    .try_press_atspi(&bus, &path, None, false, false, false)
                    .await
                {
                    Ok(Some(_)) => {
                        let until = Instant::now() + PRESS_TIMEOUT;
                        while Instant::now() < until
                            && self
                                .daemon
                                .field_state(&bus, &path)
                                .await
                                .is_some_and(|s| s.checked != *on)
                        {
                            sleep(POLL).await;
                        }
                    }
                    Ok(None) => out.error = Some("it took no background action".into()),
                    Err(e) => out.error = Some(e),
                }
            }
            Want::Text(text) => {
                let (editable, value) = self.daemon.writable_as(&bus, &path).await;
                if editable {
                    let written = self.daemon.try_write_text(&bus, &path, text, true).await;
                    out.error = written.err();
                } else if el.role == "combo box" {
                    match self.daemon.pick_option(&bus, &path, text).await {
                        Ok(chosen) => out.option = Some(chosen),
                        Err(e) => out.error = Some(e),
                    }
                }
                // Toolkits commit a spin button's typed text late: set the value itself too.
                if el.role == "spin button"
                    && value
                    && let Ok(number) = text.trim().parse::<f64>()
                    && self.daemon.set_value(&bus, &path, number).await
                    && !editable
                {
                    out.error = None;
                }
            }
        }
        out
    }

    /// Whether the window is a Firefox that is not on screen.
    async fn hidden_firefox(&self, window: Option<&str>) -> bool {
        let Ok(windows) = self.daemon.backend.list_windows().await else {
            return false;
        };
        let Some(w) = windows.iter().find(|w| Some(w.id.as_str()) == window) else {
            return false;
        };
        is_gecko_class(&w.class)
            && matches!(
                self.daemon.backend.visible_workspaces().await,
                Ok(Some(visible)) if !visible.contains(&w.workspace)
            )
    }

    /// `desktop_fill`, with the fields already resolved by [`Self::resolve_fill`].
    pub(super) async fn tool_fill(
        &mut self,
        args: &Value,
        input: &mut InputAccess<'_>,
    ) -> Result<Vec<Value>> {
        let (fields, submit) = check_args(args)?;
        let elements = (0..fields.len())
            .map(|i| {
                let id = args["fields"][i]["element_id"].as_str().unwrap_or("");
                self.element_for(id)
            })
            .collect::<Result<Vec<_>>>()?;
        let hidden_firefox = self.hidden_firefox(args["window_id"].as_str()).await;

        let mut written: Vec<Written> = Vec::with_capacity(fields.len());
        let mut stopped = None;
        for (field, el) in fields.iter().zip(&elements) {
            if let Err(e) = self.still_allowed().await {
                let why = format!("{e:#}");
                stopped = Some(why);
                break;
            }
            written.push(self.write_field(field, el).await);
        }
        while written.len() < fields.len() {
            written.push(Written {
                error: stopped.clone(),
                ..Written::default()
            });
        }

        // Read everything back until it all matches at once.
        let deadline = Instant::now() + CONFIRM_TIMEOUT;
        let states = loop {
            let mut states = Vec::with_capacity(fields.len());
            for el in &elements {
                states.push(self.daemon.field_state(&el.bus, &el.path).await);
            }
            let waiting = (0..fields.len()).any(|i| {
                written[i].error.is_none()
                    && !states[i]
                        .as_ref()
                        .is_some_and(|s| holds(&fields[i], &elements[i].role, &written[i], s))
            });
            if !waiting || Instant::now() >= deadline {
                break states;
            }
            sleep(POLL).await;
        };

        let mut lines = String::new();
        let mut right = Vec::new();
        for (i, (field, now)) in fields.iter().zip(&states).enumerate() {
            let role = elements[i].role.as_str();
            let read = now
                .as_ref()
                .is_some_and(|s| holds(field, role, &written[i], s));
            let unproven = hidden_firefox && !seen_to_change(field, role, &written[i]);
            let ok = read && !unproven;
            let result = match now {
                _ if ok => {
                    right.push((i + 1).to_string());
                    if written[i].already {
                        "ok (already)".to_string()
                    } else {
                        "ok".to_string()
                    }
                }
                _ if read => "reads as wanted, but can't be confirmed".to_string(),
                Some(s) => held(field, role, s),
                None => "can't be read back".to_string(),
            };
            let why = written[i]
                .error
                .as_ref()
                .filter(|_| !read)
                .map(|e| format!(" (not written: {e})"))
                .unwrap_or_default();
            let _ = write!(lines, "\n{} {}: {result}{why}", i + 1, field.label());
        }

        let unsent = submit
            .as_ref()
            .map(|b| format!(". {b:?} was not pressed"))
            .unwrap_or_default();
        let failed = fields.len() - right.len();
        if failed > 0 || stopped.is_some() {
            let right = if right.is_empty() {
                "none".to_string()
            } else {
                right.join(", ")
            };
            let note = if hidden_firefox { HIDDEN_FIREFOX } else { "" };
            bail!(
                "{failed} of {} fields not confirmed{unsent}. Right: {right}; repeat only the others{lines}{note}",
                fields.len()
            );
        }
        let count = fields.len();
        let mut head = format!("Filled {count} field(s), each read back from the app");
        if let Some(name) = &submit {
            match self.submit_fill(args, name, input).await {
                Ok(how) => {
                    let _ = write!(head, "; submitted: {how}");
                }
                Err(e) => bail!(
                    "All {count} fields are confirmed (don't repeat them), but {name:?} was not pressed: {e:#}{lines}"
                ),
            }
        }
        Ok(vec![
            json!({ "type": "text", "text": format!("{head}{lines}") }),
        ])
    }

    async fn submit_fill(
        &mut self,
        args: &Value,
        name: &str,
        input: &mut InputAccess<'_>,
    ) -> Result<String> {
        // Filling may have enabled the button, or rebuilt it.
        let window = args["window_id"].as_str().unwrap_or("").to_string();
        let deadline = Instant::now() + FIND_TIMEOUT;
        let id = loop {
            self.fresh_map(Some(&window)).await?;
            let why = match pick(&self.elements, &button(name), BUTTON_ROLES) {
                Pick::Found(id) => {
                    if self.elements.get(&id).is_some_and(|e| e.enabled) {
                        break id;
                    }
                    "the button is disabled".to_string()
                }
                Pick::Missing(why) | Pick::Refused(why) => why,
            };
            if Instant::now() >= deadline {
                bail!("{why}");
            }
            sleep(Duration::from_millis(100)).await;
        };
        let press = json!({ "element_id": id, "pointer": false });
        if !self.in_screen_lease
            && let Err(e) = self.check_confirm_gate("desktop_press", &press, None).await
        {
            bail!("{}", format!("{e:#}").replace(" No input was sent.", ""));
        }
        self.still_allowed().await?;
        let bus = self.elements.get(&id).map(|e| e.bus.clone());
        let watch = match bus {
            Some(bus) => self.daemon.watch_app(&bus).await,
            None => None,
        };
        let content = self.tool_press(&press, None, input).await?;
        let started = Instant::now();
        match watch {
            Some(mut w) => {
                w.settle(a11y_events::QUIET, a11y_events::MAX_WAIT).await;
            }
            None => sleep(Duration::from_millis(DEFAULT_BACKGROUND_SETTLE_MS)).await,
        }
        self.recent_action_settled_ms = started.elapsed().as_millis() as u64;
        Ok(content
            .first()
            .and_then(|c| c["text"].as_str())
            .unwrap_or("pressed")
            .to_string())
    }
}

impl SharedDaemon {
    async fn watch_app(&self, bus: &str) -> Option<a11y_events::EventWatch> {
        #[cfg(test)]
        if self.has_fake_atspi() {
            return None;
        }
        self.ensure_a11y().await.ok()?.watch_app_events(bus).await
    }

    async fn field_state(&self, bus: &str, path: &str) -> Option<FieldState> {
        #[cfg(test)]
        if let Some(fake) = self.fake_atspi.lock().unwrap().as_ref() {
            return fake.nodes.get(path).map(|n| FieldState {
                name: n.name.clone().unwrap_or_default(),
                text: n.options.is_empty().then(|| n.text.clone()),
                checked: n.checked.unwrap_or(false),
                enabled: true,
                ..FieldState::default()
            });
        }
        self.ensure_a11y().await.ok()?.field_state(bus, path).await
    }

    /// Whether the element takes text (`EditableText`) and a number (`Value`).
    async fn writable_as(&self, bus: &str, path: &str) -> (bool, bool) {
        #[cfg(test)]
        if let Some(fake) = self.fake_atspi.lock().unwrap().as_ref() {
            return (fake.nodes.get(path).is_some_and(|n| n.editable), false);
        }
        let Ok(a11y) = self.ensure_a11y().await else {
            return (false, false);
        };
        let ifaces = a11y.interfaces(bus, path).await;
        let has = |name: &str| ifaces.iter().any(|i| i.ends_with(name));
        (has(".EditableText"), has(".Value"))
    }

    async fn pick_option(&self, bus: &str, path: &str, text: &str) -> Result<String, String> {
        #[cfg(test)]
        if let Some(fake) = self.fake_atspi.lock().unwrap().as_mut() {
            let node = fake.nodes.get_mut(path).ok_or("gone")?;
            let option = node
                .options
                .iter()
                .find(|o| o.eq_ignore_ascii_case(text))
                .cloned()
                .ok_or_else(|| format!("no single option matches `{text}`"))?;
            node.name = Some(option.clone());
            fake.log.push(format!("pick:{path}:{option}"));
            return Ok(option);
        }
        let a11y = self.ensure_a11y().await.map_err(|e| format!("{e:#}"))?;
        a11y.select_combo_by_text(bus, path, text).await
    }

    async fn set_value(&self, bus: &str, path: &str, value: f64) -> bool {
        match self.ensure_a11y().await {
            Ok(a11y) => a11y.set_current_value(bus, path, value).await,
            Err(_) => false,
        }
    }
}
