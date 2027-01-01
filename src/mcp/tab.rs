//! `desktop_tab`: read and act in the page a Chromium or Electron window shows, over DevTools on a
//! loopback port the user opened and named. No focus and no pointer. Nothing the agent sends is
//! ever run as JavaScript: the functions below are fixed, its text is only an argument to them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::devtools::{self, Ws};
use super::fill::{self, Field, Pick, TEXT_ROLES, short};
use super::{ClientSession, confirm_gate_match, target_window_block_reason, text_content, window};
use crate::a11y::element_map::{ElementMap, UiElement, ViewOpts, finalize, role_abbrev};
use crate::types::{Rect, WindowInfo};

const FIND_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the page has to stop changing after an action.
const QUIET_CAP: Duration = Duration::from_secs(2);
const QUIET_POLL: Duration = Duration::from_millis(100);
const MAX_NODES: usize = 3000;
const MAX_FRAMES: usize = 20;
const NAME_MAX: usize = 80;
const PASSWORD: &str = "password text";

/// Whether a field holds a secret, also one a "show password" button has revealed.
const SECRET: &str = "function(){const s=getComputedStyle(this).webkitTextSecurity;return this.type==='password'||/passw/i.test([this.autocomplete,this.name,this.id].join(' '))||(!!s&&s!=='none')}";
/// Called on the target with what is at the click point: nothing when something else is there,
/// else the labels of the buttons the click lands in.
const HIT: &str = "function(hit){const labels=[];let found=false,refuse='';for(let n=hit;n;n=n.parentNode||n.host){if(n===this||n.control===this)found=true;const c=n.control||n;if(c.type==='file')refuse='file';if(n.tagName==='A'&&n.hasAttribute('download'))refuse='download';if(n.matches&&n.matches('a,button,input[type=submit],input[type=button],input[type=image],[role=button]'))labels.push(String(n.getAttribute('aria-label')||n.innerText||(n.tagName==='INPUT'?n.value:'')||n.title||'').slice(0,100))}return found?{labels,refuse}:null}";
/// Focus is on the element; select what a text replaces.
const PREPARE: &str = "function(replace){if(this.tagName==='SELECT')return 'select';if(this.getRootNode().activeElement!==this)return 'unfocused';if(this.disabled||this.readOnly)return 'readonly';if(this.isContentEditable){const s=getSelection();s.selectAllChildren(this);if(!replace)s.collapseToEnd();return 'rich'}if(this.tagName==='TEXTAREA'||(this.tagName==='INPUT'&&!['checkbox','radio','file','button','submit','reset','image','hidden','password'].includes(this.type))){this.select();return 'plain'}return 'no'}";
const VALUE: &str = "function(){if(this.type==='password')return null;if(this.tagName==='SELECT')return this.selectedOptions[0]?this.selectedOptions[0].label:'';return this.value!==undefined?String(this.value):this.innerText}";
const SELECT: &str = "function(want){const w=want.trim().toLowerCase(),all=[...this.options],m=all.filter(o=>o.label.trim().toLowerCase()===w);if(m.length!==1||m[0].disabled||this.disabled)return{options:all.slice(0,20).map(o=>o.label)};if(!m[0].selected){this.focus();this.selectedIndex=m[0].index;this.dispatchEvent(new Event('input',{bubbles:true}));this.dispatchEvent(new Event('change',{bubbles:true}))}return{chosen:m[0].label}}";
const FOCUSED: &str = "function(){return this.getRootNode().activeElement===this}";
/// The label of the button Enter would press in this element's form.
const DEFAULT_BUTTON: &str = "function(){const f=this.form;if(!f)return '';const b=[...f.elements].find(e=>e.type==='submit'||e.type==='image')||f.querySelector('input[type=image]');return b?String(b.getAttribute('aria-label')||b.innerText||b.value||b.title||'').slice(0,100):''}";

/// Key name, DOM `key` (and `code`), Windows key code, text.
const KEYS: &[(&str, &str, u32, &str)] = &[
    ("enter", "Enter", 13, "\r"),
    ("tab", "Tab", 9, ""),
    ("escape", "Escape", 27, ""),
    ("up", "ArrowUp", 38, ""),
    ("down", "ArrowDown", 40, ""),
    ("left", "ArrowLeft", 37, ""),
    ("right", "ArrowRight", 39, ""),
    ("pageup", "PageUp", 33, ""),
    ("pagedown", "PageDown", 34, ""),
];

pub(crate) fn tool_definition() -> Value {
    json!({
        "name": "desktop_tab",
        "description": "Read or act in a Chromium/Electron window's page without focus. window_id alone reads it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "window_id": { "type": "string" },
                "target": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" }, "role": { "type": "string" },
                        "near": { "type": "string" }, "nth": { "type": "integer" }
                    }
                },
                "text": { "type": "string", "description": "For a field, or a dropdown's option." },
                "replace": { "type": "boolean", "description": "Default true." },
                "press": { "type": "boolean", "description": "Click `target`." },
                "key": { "type": "string", "description": "enter, tab, escape, up, down, left, right, pageup, pagedown" }
            },
            "required": ["window_id"]
        }
    })
}

#[derive(Debug)]
pub(super) struct TabArgs {
    target: Option<Field>,
    text: Option<String>,
    replace: bool,
    press: bool,
    key: Option<&'static (&'static str, &'static str, u32, &'static str)>,
}

impl TabArgs {
    fn acts(&self) -> bool {
        self.press || self.text.is_some() || self.key.is_some()
    }
}

/// The arguments besides `window_id`, checked before anything else happens.
pub(super) fn check_args(args: &Value) -> Result<TabArgs> {
    let given = |k: &str| args.get(k).filter(|v| !v.is_null());
    let flag = |k: &str, default| match given(k) {
        None => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| anyhow!("`{k}` must be a boolean")),
    };
    let target = match given("target") {
        None => None,
        Some(t) => {
            let text = |k: &str| {
                t.get(k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let (name, near) = (text("name"), text("near"));
            if name.is_none() && near.is_none() {
                bail!("`target` needs `name` or `near`");
            }
            let nth = t.get("nth").and_then(Value::as_u64).map(|n| n as usize);
            Some(Field::new(
                name.unwrap_or_default(),
                text("role"),
                near,
                nth,
            ))
        }
    };
    let text = match given("text") {
        None => None,
        Some(v) => Some(v.as_str().context("`text` must be a string")?.to_string()),
    };
    let key = match given("key") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .and_then(|name| KEYS.iter().find(|k| k.0 == name))
                .ok_or_else(|| {
                    anyhow!(
                        "`key` must be one of {}",
                        KEYS.iter().map(|k| k.0).collect::<Vec<_>>().join(", ")
                    )
                })?,
        ),
    };
    let out = TabArgs {
        press: flag("press", false)?,
        replace: flag("replace", true)?,
        target,
        text,
        key,
    };
    if out.press && (out.text.is_some() || out.key.is_some()) {
        bail!("`press` goes alone: no `text` or `key` with it");
    }
    if (out.press || out.text.is_some()) && out.target.is_none() {
        bail!("`press` and `text` need a `target`");
    }
    if out.target.is_some() && !out.acts() {
        bail!("`target` needs `press`, `text` or `key`; leave it out to read the page");
    }
    Ok(out)
}

/// Whether every step is a `desktop_tab`: its replies already show the page.
pub(super) fn only_tab(actions: &[Value]) -> bool {
    actions.iter().all(|a| a["tool"] == "desktop_tab")
}

/// Pages that are the browser's own: read, never acted on.
fn browser_page(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        scheme.as_str(),
        "chrome"
            | "chrome-untrusted"
            | "chrome-extension"
            | "chrome-search"
            | "chrome-error"
            | "devtools"
            | "edge"
            | "brave"
            | "vivaldi"
            | "opera"
            | "extension"
            | "moz-extension"
            | "view-source"
    ) || (scheme == "about" && url != "about:blank")
}

/// The page title a window title shows: without the browser's own name after it.
fn tab_name(window_title: &str) -> &str {
    const BROWSERS: &[&str] = &[
        "Google Chrome",
        "Google Chrome Beta",
        "Google Chrome Dev",
        "Google Chrome for Testing",
        "Chromium",
        "Brave",
        "Vivaldi",
        "Microsoft Edge",
        "Microsoft\u{200b} Edge",
        "Opera",
    ];
    for sep in [" - ", " \u{2013} ", " \u{2014} "] {
        if let Some((page, browser)) = window_title.rsplit_once(sep)
            && BROWSERS.contains(&browser)
        {
            return page;
        }
    }
    window_title
}

/// Chrome's target list is HTML-escaped.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

struct Tab {
    port: u16,
    id: String,
    title: String,
    /// Cross-site frames: their contents are other targets, not read.
    foreign_frames: usize,
}

/// The connection address of a listed page, never taken from it: only checked.
fn page_path(entry: &Value, port: u16) -> Result<String> {
    let id = entry["id"].as_str().unwrap_or("");
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("DevTools listed a page with an odd ID");
    }
    if let Some(url) = entry["webSocketDebuggerUrl"].as_str() {
        let host = url
            .strip_prefix("ws://")
            .and_then(|u| u.split('/').next())
            .unwrap_or("");
        if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
            bail!("DevTools on port {port} points somewhere else: refused");
        }
    }
    Ok(format!("/devtools/page/{id}"))
}

async fn open(port: u16, id: &str) -> Result<Ws> {
    Ws::connect(port, &format!("/devtools/page/{id}")).await
}

/// The page `window` shows, on a port of its own process. Never a guess.
async fn find_tab(ports: &[u16], windows: &[WindowInfo], window: &WindowInfo) -> Result<Tab> {
    let listed = ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let port = window
        .pid
        .and_then(|pid| {
            ports
                .iter()
                .copied()
                .find(|&p| devtools::port_belongs_to(p, pid))
        })
        .ok_or_else(|| {
            anyhow!(
                "No DevTools port the user named ({listed}) belongs to the process of window {}: the browser has to be started with --remote-debugging-port by the user. Nothing was sent",
                window.id
            )
        })?;
    let list = devtools::get_json(port, "/json/list").await?;
    let list = list.as_array().context("DevTools sent no target list")?;
    let name = tab_name(&window.title);
    if windows
        .iter()
        .any(|w| w.id != window.id && w.pid == window.pid && tab_name(&w.title) == name)
    {
        bail!(
            "Another window of this program has the same title {name:?}: can't tell their tabs apart. Nothing was sent"
        );
    }
    let mut matching = Vec::new();
    for entry in list {
        let title = entry["title"].as_str().map(unescape).unwrap_or_default();
        if entry["type"] == "page" && !name.is_empty() && title == name {
            page_path(entry, port)?;
            matching.push(entry["id"].as_str().unwrap_or("").to_string());
        }
    }
    if matching.len() > 1 {
        let mut visible = Vec::new();
        for id in &matching {
            let state = open(port, id)
                .await?
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": "document.visibilityState", "returnByValue": true }),
                )
                .await?;
            if state["result"]["value"] == "visible" {
                visible.push(id.clone());
            }
        }
        if visible.len() != 1 {
            bail!(
                "{} tabs are titled {name:?} and which one window {} shows can't be told. Nothing was sent",
                matching.len(),
                window.id
            );
        }
        matching = visible;
    }
    let Some(id) = matching.pop() else {
        bail!(
            "No tab on DevTools port {port} has the title of window {} ({:?}). Nothing was sent",
            window.id,
            short(name)
        );
    };
    let foreign_frames = list
        .iter()
        .filter(|e| e["type"] == "iframe" && e["parentId"] == id.as_str())
        .count();
    Ok(Tab {
        port,
        id,
        title: name.to_string(),
        foreign_frames,
    })
}

/// What the page shows. An element's `path` is its DOM node.
struct Page {
    map: ElementMap,
    url: String,
    truncated: bool,
}

fn role_of(ax: &str) -> Option<&str> {
    Some(match ax {
        "button" => "push button",
        "textbox" | "searchbox" => "entry",
        "combobox" | "ComboBoxMenuButton" | "ComboBoxSelect" => "combo box",
        "checkbox" => "check box",
        "radio" => "radio button",
        "switch" => "switch",
        "link" => "link",
        "heading" => "heading",
        "StaticText" => "text",
        "menuitem" => "menu item",
        "menuitemcheckbox" => "check menu item",
        "menuitemradio" => "radio menu item",
        "tab" => "page tab",
        "option" | "listitem" => "list item",
        "spinbutton" => "spin button",
        "slider" => "slider",
        "row" => "table row",
        "cell" | "gridcell" | "columnheader" | "rowheader" => "table cell",
        "treeitem" => "tree item",
        "alert" | "status" => "status bar",
        "image" => "image",
        _ => return None,
    })
}

fn cut(s: &str) -> (String, Option<String>) {
    match s.char_indices().nth(NAME_MAX) {
        Some((at, _)) => (format!("{}…", &s[..at]), Some(s.to_string())),
        None => (s.to_string(), None),
    }
}

/// Add the elements of one frame's accessibility tree, in document order.
fn add_frame(nodes: &[Value], out: &mut Vec<UiElement>, truncated: &mut bool) {
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|n| Some((n["nodeId"].as_str()?, n)))
        .collect();
    let Some(root) = nodes.first() else { return };
    let mut stack = vec![(root, None::<usize>, 0usize)];
    let mut seen = 0;
    while let Some((node, parent, depth)) = stack.pop() {
        seen += 1;
        if seen > nodes.len() || out.len() >= MAX_NODES {
            *truncated = out.len() >= MAX_NODES;
            break;
        }
        let ax = node["role"]["value"].as_str().unwrap_or("");
        let name = node["name"]["value"].as_str().unwrap_or("").trim();
        let property = |key: &str| {
            node["properties"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|p| p["name"] == key)
                .map(|p| &p["value"]["value"])
        };
        let is_on = |v: Option<&Value>| {
            v.is_some_and(|v| v.as_bool() == Some(true) || v == "true" || v == "mixed")
        };
        let focused = is_on(property("focused"));
        let role = role_of(ax).or_else(|| {
            (property("focusable").is_some()
                && !name.is_empty()
                && !matches!(ax, "RootWebArea" | "Iframe"))
            .then_some(ax)
        });
        let mut under = parent;
        if let Some(role) = role
            && node["ignored"] != true
            && let Some(dom) = node["backendDOMNodeId"].as_u64()
            && !(role == "text" && name.is_empty())
        {
            let value = match &node["value"]["value"] {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            // A heading's or a link's "value" is its level or address.
            let value = value.filter(|_| TEXT_ROLES.contains(&role) || role == "slider");
            let (name, full_name) = cut(name);
            let (value, full_value) = match value.as_deref().map(cut) {
                Some((v, full)) => (Some(v), full),
                None => (None, None),
            };
            under = Some(out.len());
            out.push(UiElement {
                id: format!("e{}", out.len() + 1),
                path: dom.to_string(),
                role: role.to_string(),
                name,
                full_name,
                value,
                full_value,
                depth,
                focused,
                enabled: !is_on(property("disabled")),
                checked: is_on(property("checked")) || is_on(property("pressed")),
                expanded: property("expanded").and_then(Value::as_bool),
                parent,
                rect: Rect::new(0, 0, 0, 0),
                ..UiElement::default()
            });
        }
        // What a field holds is its value; a closed `<select>`'s options are only its popup's.
        if matches!(role, Some("entry" | "spin button" | "slider")) || ax == "MenuListPopup" {
            continue;
        }
        for child in node["childIds"].as_array().into_iter().flatten().rev() {
            if let Some(c) = child.as_str().and_then(|id| by_id.get(id)) {
                stack.push((c, under, depth + 1));
            }
        }
    }
}

fn frame_ids(tree: &Value, out: &mut Vec<String>) {
    if let Some(id) = tree["frame"]["id"].as_str()
        && out.len() < MAX_FRAMES
    {
        out.push(id.to_string());
    }
    for child in tree["childFrames"].as_array().into_iter().flatten() {
        frame_ids(child, out);
    }
}

async fn resolve(ws: &mut Ws, node: u64) -> Result<String> {
    let found = ws
        .call("DOM.resolveNode", json!({ "backendNodeId": node }))
        .await?;
    Ok(found["object"]["objectId"]
        .as_str()
        .context("The element is gone")?
        .to_string())
}

/// Run one of this module's functions on an element.
async fn run(ws: &mut Ws, on: &str, function: &str, arguments: Value) -> Result<Value> {
    let mut out = ws
        .call(
            "Runtime.callFunctionOn",
            json!({ "objectId": on, "functionDeclaration": function, "arguments": arguments, "returnByValue": true }),
        )
        .await?;
    if out.get("exceptionDetails").is_some() {
        bail!("The page could not be asked about the element");
    }
    Ok(out["result"]["value"].take())
}

fn node_of(el: &UiElement) -> u64 {
    el.path.parse().unwrap_or(0)
}

async fn read_page(ws: &mut Ws) -> Result<Page> {
    let tree = ws.call("Page.getFrameTree", json!({})).await?;
    let url = tree["frameTree"]["frame"]["url"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let mut frames = Vec::new();
    frame_ids(&tree["frameTree"], &mut frames);
    let mut elements = Vec::new();
    let mut truncated = false;
    for (i, frame) in frames.iter().enumerate() {
        let ax = ws
            .call("Accessibility.getFullAXTree", json!({ "frameId": frame }))
            .await;
        match ax {
            Ok(ax) => add_frame(
                ax["nodes"].as_array().map_or(&[], Vec::as_slice),
                &mut elements,
                &mut truncated,
            ),
            // A child frame can go away between the two calls.
            Err(e) if i == 0 => return Err(e),
            Err(_) => {}
        }
    }
    for el in &mut elements {
        if !TEXT_ROLES.contains(&el.role.as_str()) {
            continue;
        }
        // Not being able to tell counts as secret.
        let secret = el.name.to_lowercase().contains("password")
            || match resolve(ws, node_of(el)).await {
                Ok(object) => !matches!(
                    run(ws, &object, SECRET, json!([])).await,
                    Ok(Value::Bool(false))
                ),
                Err(_) => true,
            };
        if secret {
            el.role = PASSWORD.to_string();
            el.value = None;
            el.full_value = None;
        }
    }
    Ok(Page {
        map: ElementMap::from_elements(finalize(elements)),
        url,
        truncated,
    })
}

/// The page's lines, each with its DOM node, limited like a snapshot's.
fn lines(page: &Page) -> Result<(Vec<(String, String)>, usize)> {
    let view = page.map.view(&ViewOpts {
        scope_window: true,
        ..ViewOpts::default()
    })?;
    let lines = view
        .lines
        .into_iter()
        .filter_map(|(id, body)| Some((page.map.get(&id)?.path.clone(), body)))
        .collect();
    Ok((lines, view.omitted))
}

fn whole(page: &Page) -> Result<String> {
    let (lines, omitted) = lines(page)?;
    let mut out: String = lines.iter().map(|(_, l)| format!("\n{l}")).collect();
    if omitted > 0 || page.truncated {
        let _ = write!(out, "\n({omitted} more elements not shown)");
    }
    if lines.is_empty() {
        out.push_str("\n(nothing to show)");
    }
    Ok(out)
}

/// What changed, or the whole page when most of it did.
fn changes(before: &Page, after: &Page) -> Result<String> {
    let (old, _) = lines(before)?;
    let (new, _) = lines(after)?;
    let old_by: HashMap<&str, &str> = old.iter().map(|(k, l)| (&**k, &**l)).collect();
    let new_by: HashMap<&str, &str> = new.iter().map(|(k, l)| (&**k, &**l)).collect();
    let mut out = String::new();
    let mut count = 0;
    for (k, l) in &old {
        if !new_by.contains_key(&**k) {
            count += 1;
            let _ = write!(out, "\n- {l}");
        }
    }
    for (k, l) in &new {
        let sign = match old_by.get(&**k) {
            None => '+',
            Some(o) if *o != l => '~',
            Some(_) => continue,
        };
        count += 1;
        let _ = write!(out, "\n{sign} {l}");
    }
    if count == 0 {
        return Ok("\n(nothing on the page changed)".to_string());
    }
    if count > new.len().max(8) {
        return whole(after);
    }
    Ok(out)
}

/// The URL without what may carry tokens.
fn shown_url(url: &str) -> String {
    short(url.split(['?', '#']).next().unwrap_or(""))
}

fn label(el: &UiElement) -> String {
    format!("{} {:?}", role_abbrev(&el.role), short(&el.name))
}

/// Why nothing may be done to `el`, if so.
fn untouchable(el: &UiElement) -> Result<()> {
    if el.role == PASSWORD {
        bail!("That is a password field: desktop_tab never writes or reads one");
    }
    if !el.enabled {
        bail!("{} is disabled", label(el));
    }
    Ok(())
}

impl ClientSession {
    /// `--confirm-before`, by what the action would press.
    fn tab_gate(&self, names: &[String]) -> Result<()> {
        let labels = self.daemon.confirm_before();
        if self.in_screen_lease {
            return Ok(());
        }
        if let Some(name) = names
            .iter()
            .find(|n| confirm_gate_match(&labels, n).is_some())
        {
            bail!(
                "Pressing `{}` needs the user's approval first (--confirm-before {}). Ask with desktop_request_screen, with the step that clicks it in the window. No input was sent",
                short(name.trim()),
                labels.join("|")
            );
        }
        Ok(())
    }

    /// The guards again, and the same tab still in the window, right before input.
    async fn tab_still(&self, window_id: &str, tab: &Tab) -> Result<()> {
        if self.client_gone() {
            bail!("the client disconnected");
        }
        self.daemon.require_writable("desktop_tab").await?;
        let windows = self.daemon.backend.list_windows().await?;
        let allowed = self.daemon.allowed_workspaces();
        if let Some(why) = target_window_block_reason(&allowed, &windows, Some(window_id)) {
            bail!("{why}");
        }
        let window = windows
            .iter()
            .find(|w| w.id == window_id)
            .context("The window closed. Nothing was sent")?;
        let now = find_tab(&self.daemon.devtools_ports(), &windows, window).await?;
        if now.id != tab.id {
            bail!("The window shows another tab now. Nothing was sent");
        }
        Ok(())
    }

    pub(super) async fn tool_tab(&mut self, args: &Value) -> Result<Vec<Value>> {
        let ports = self.daemon.devtools_ports();
        if ports.is_empty() {
            bail!("desktop_tab is off: the user turns it on with `serve --devtools-port <port>`");
        }
        if self.daemon.vision_only() {
            bail!("vision-only mode: desktop_tab reads the page as text");
        }
        let request = check_args(args)?;
        let windows = self.daemon.backend.list_windows().await?;
        let window = window::named_window(&windows, args)?.clone();
        let tab = find_tab(&ports, &windows, &window).await?;
        let mut ws = open(tab.port, &tab.id).await?;
        let page = read_page(&mut ws).await?;
        let mut head = format!(
            "tab {:?} {} (window {})",
            short(&tab.title),
            shown_url(&page.url),
            window.id
        );
        if tab.foreign_frames > 0 {
            let _ = write!(
                head,
                "\n({} frame(s) from another site: their contents are not shown)",
                tab.foreign_frames
            );
        }
        if !request.acts() {
            return Ok(text_content(format!("{head}{}", whole(&page)?)));
        }
        if browser_page(&page.url) {
            bail!("That is the browser's own page: it can only be read. Nothing was sent");
        }
        let (done, after) = self
            .act_in_tab(&mut ws, &window.id, &tab, page, &request)
            .await?;
        Ok(text_content(format!("{done} in {head}{after}")))
    }

    /// Returns what was done, in a line, and what changed.
    async fn act_in_tab(
        &mut self,
        ws: &mut Ws,
        window_id: &str,
        tab: &Tab,
        mut page: Page,
        request: &TabArgs,
    ) -> Result<(String, String)> {
        let element = match &request.target {
            None => None,
            Some(field) => {
                let deadline = Instant::now() + FIND_TIMEOUT;
                loop {
                    let roles: Vec<&str> = if request.text.is_some() {
                        TEXT_ROLES.to_vec()
                    } else {
                        page.map
                            .elements()
                            .iter()
                            .map(|e| e.role.as_str())
                            .collect()
                    };
                    match fill::pick(&page.map, field, &roles) {
                        Pick::Found(id) => break page.map.get(&id).cloned(),
                        Pick::Refused(why) => bail!("{}: {why}. Nothing was sent", field.label()),
                        Pick::Missing(why) if Instant::now() >= deadline => {
                            bail!("{}: {why}. Nothing was sent", field.label())
                        }
                        Pick::Missing(_) => {}
                    }
                    sleep(QUIET_POLL).await;
                    page = read_page(ws).await?;
                }
            }
        };
        if let Some(el) = &element {
            untouchable(el)?;
            if request.press {
                self.tab_gate(std::slice::from_ref(&el.match_name().to_string()))?;
            }
        }
        ws.call("Page.enable", json!({})).await?;
        ws.call(
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }),
        )
        .await?;

        let object = match &element {
            Some(el) => Some(resolve(ws, node_of(el)).await?),
            None => None,
        };
        let mut done = Vec::new();
        let mut typed = None;
        if let (true, Some(el), Some(object)) = (request.press, &element, &object) {
            self.click(ws, window_id, tab, el, object).await?;
            done.push(format!("Pressed {}", label(el)));
        }
        if let (Some(text), Some(el), Some(object)) = (&request.text, &element, &object) {
            self.tab_still(window_id, tab).await?;
            ws.call("DOM.focus", json!({ "backendNodeId": node_of(el) }))
                .await?;
            let kind = run(ws, object, PREPARE, json!([{ "value": request.replace }])).await?;
            let want = match kind.as_str() {
                Some("select") => {
                    let got = run(ws, object, SELECT, json!([{ "value": text }])).await?;
                    let Some(chosen) = got["chosen"].as_str() else {
                        let options: Vec<&str> = got["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect();
                        bail!(
                            "No single option {:?} in {}; it has: {}. Nothing was changed",
                            short(text),
                            label(el),
                            short(&options.join(", "))
                        );
                    };
                    chosen.to_string()
                }
                Some(kind @ ("plain" | "rich")) => {
                    let old = run(ws, object, VALUE, json!([])).await?;
                    let old = old.as_str().unwrap_or("");
                    // Rich text keeps its caret at the end; a plain field is replaced whole.
                    let want = match (request.replace, kind) {
                        (true, _) => text.clone(),
                        (false, _) => format!("{old}{text}"),
                    };
                    let send = if kind == "plain" { &want } else { text };
                    if send.is_empty() {
                        if request.replace {
                            send_key(ws, "Delete", 46, "").await?;
                        }
                    } else {
                        ws.call("Input.insertText", json!({ "text": send })).await?;
                    }
                    want
                }
                Some("readonly") => bail!("{} is read-only", label(el)),
                Some("unfocused") => bail!("{} did not take the focus: nothing typed", label(el)),
                _ => bail!("{} takes no text", label(el)),
            };
            done.push(format!("Put {:?} into {}", short(&want), label(el)));
            typed = Some((object.clone(), want, kind == "rich"));
        }
        if let Some(&(name, key, code, text)) = request.key {
            // Typing may have changed what has the focus, or the button Enter presses.
            let now = read_page(ws).await?;
            if let (Some(el), Some(object), None) = (&element, &object, &request.text) {
                self.tab_still(window_id, tab).await?;
                ws.call("DOM.focus", json!({ "backendNodeId": node_of(el) }))
                    .await?;
                if run(ws, object, FOCUSED, json!([])).await? != true {
                    bail!("{} did not take the focus: nothing sent", label(el));
                }
            }
            if name == "enter" {
                let focused = element
                    .clone()
                    .or_else(|| now.map.elements().iter().rfind(|e| e.focused).cloned());
                if let Some(el) = focused {
                    let object = resolve(ws, node_of(&el)).await?;
                    let button = run(ws, &object, DEFAULT_BUTTON, json!([])).await?;
                    self.tab_gate(&[
                        el.match_name().to_string(),
                        button.as_str().unwrap_or("").to_string(),
                    ])?;
                }
            }
            self.tab_still(window_id, tab).await?;
            send_key(ws, key, code, text).await?;
            done.push(format!("Sent {name}"));
        }

        // Quiet: two reads in a row show the same.
        let deadline = Instant::now() + QUIET_CAP;
        let mut after: Option<Page> = None;
        loop {
            sleep(QUIET_POLL).await;
            match read_page(ws).await {
                Ok(now) => {
                    let same = match &after {
                        Some(last) => lines(last)? == lines(&now)?,
                        None => false,
                    };
                    after = Some(now);
                    if same {
                        break;
                    }
                }
                // A page that is loading has no tree for a moment.
                Err(e) if Instant::now() >= deadline => {
                    after.is_none().then(|| done.push(format!("({e:#})")));
                    break;
                }
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        // What the field holds now: pages rewrite what was typed.
        if let Some((object, want, rich)) = typed
            && let Ok(now) = run(ws, &object, VALUE, json!([])).await
            && let Some(now) = now.as_str()
        {
            let holds = if rich {
                now.trim_end().ends_with(want.trim_end())
            } else {
                now.replace("\r\n", "\n") == want.replace("\r\n", "\n")
            };
            if !holds {
                bail!(
                    "The page holds {:?}, not {:?}: it rewrote or refused what was typed",
                    short(now),
                    short(&want)
                );
            }
        }
        let shown = match &after {
            Some(after) if after.url != page.url => {
                format!("\nnow at {}{}", shown_url(&after.url), whole(after)?)
            }
            Some(after) => changes(&page, after)?,
            None => "\n(the page could not be read afterwards: read it again)".to_string(),
        };
        Ok((done.join(", "), shown))
    }

    /// A real mouse click in the middle of the element, if nothing covers it there.
    async fn click(
        &self,
        ws: &mut Ws,
        window_id: &str,
        tab: &Tab,
        el: &UiElement,
        object: &str,
    ) -> Result<()> {
        let node = json!({ "backendNodeId": node_of(el) });
        ws.call("DOM.scrollIntoViewIfNeeded", node.clone()).await?;
        let quads = ws.call("DOM.getContentQuads", node).await?;
        let corners: Vec<f64> = quads["quads"][0]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_f64)
            .collect();
        if corners.len() != 8 {
            bail!("{} has no visible area. Nothing was sent", label(el));
        }
        let x = corners.iter().step_by(2).sum::<f64>() / 4.0;
        let y = corners.iter().skip(1).step_by(2).sum::<f64>() / 4.0;
        // The quads are relative to the view, the hit test to the document.
        let view = ws.call("Page.getLayoutMetrics", json!({})).await?;
        let scrolled = |k: &str| view["cssVisualViewport"][k].as_f64().unwrap_or(0.0);
        let (at_x, at_y) = (x + scrolled("pageX"), y + scrolled("pageY"));
        let at = ws
            .call(
                "DOM.getNodeForLocation",
                json!({ "x": at_x as i64, "y": at_y as i64, "includeUserAgentShadowDOM": false }),
            )
            .await?;
        let at = resolve(ws, at["backendNodeId"].as_u64().unwrap_or(0)).await?;
        let hit = run(ws, object, HIT, json!([{ "objectId": at }])).await?;
        if hit.is_null() {
            bail!(
                "Something else covers {} (a banner, a dialog): read the page. Nothing was sent",
                label(el)
            );
        }
        match hit["refuse"].as_str() {
            Some("file") => {
                bail!("That opens a file chooser, which is the user's. Nothing was sent")
            }
            Some("download") => bail!("That link downloads a file. Nothing was sent"),
            _ => {}
        }
        let names: Vec<String> = hit["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        self.tab_gate(&names)?;
        self.tab_still(window_id, tab).await?;
        for (kind, button, buttons) in [
            ("mouseMoved", "none", 0),
            ("mousePressed", "left", 1),
            ("mouseReleased", "left", 0),
        ] {
            ws.call(
                "Input.dispatchMouseEvent",
                json!({ "type": kind, "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": 1 }),
            )
            .await?;
        }
        Ok(())
    }
}

async fn send_key(ws: &mut Ws, key: &str, code: u32, text: &str) -> Result<()> {
    let mut down =
        json!({ "type": "keyDown", "key": key, "code": key, "windowsVirtualKeyCode": code });
    if !text.is_empty() {
        down["text"] = json!(text);
    }
    ws.call("Input.dispatchKeyEvent", down).await?;
    let up = json!({ "type": "keyUp", "key": key, "code": key, "windowsVirtualKeyCode": code });
    ws.call("Input.dispatchKeyEvent", up).await?;
    Ok(())
}

#[cfg(test)]
#[path = "tab_tests.rs"]
mod tests;
