pub mod element_map;
pub mod events;
pub mod search;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::task::JoinSet;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::a11y::element_map::{ElementMap, UiElement};
use crate::types::{Rect, WindowInfo};

/// Default limits to prevent 5,000+ node Chromium/Electron AT-SPI2 blowups.
pub const DEFAULT_MAX_ELEMENTS: usize = 200;
pub const DEFAULT_MAX_DEPTH: usize = 40;
const MAX_CONCURRENT_QUERIES: usize = 24;
const MAX_NODES_VISITED: usize = 2500;
/// Nodes a walk visits at most: more when the caller asked for more elements than usual.
fn max_nodes(max_elements: usize) -> usize {
    MAX_NODES_VISITED.max(max_elements.saturating_add(max_elements / 4))
}
const MAX_NAME_CHARS: usize = 40;
const MAX_VALUE_CHARS: usize = 40;
/// How much of a field's text is read for searching.
const MAX_SEARCH_VALUE_CHARS: usize = 2000;
const AT_ELEMENT_LIMIT: &str = "its element limit";
const AT_NODE_LIMIT: &str = "its node limit";
const AT_TIME_LIMIT: &str = "its time limit";
const MAX_TEXT_NAME_CHARS: i32 = 256;
const APP_NAME_TIMEOUT: Duration = Duration::from_millis(250);
const NODE_CALL_TIMEOUT: Duration = Duration::from_millis(500);
const CACHE_CALL_TIMEOUT: Duration = Duration::from_millis(1500);
const SOFT_SNAPSHOT_DEADLINE: Duration = Duration::from_millis(4500);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

// AT-SPI2 state bit positions: values of `AtspiStateType` in
// /usr/include/at-spi-2.0/atspi/atspi-constants.h.
const STATE_ACTIVE: usize = 1;
const STATE_CHECKED: usize = 4;
const STATE_COLLAPSED: usize = 5;
const STATE_DEFUNCT: usize = 6;
const STATE_EDITABLE: usize = 7;
const STATE_ENABLED: usize = 8;
const STATE_EXPANDED: usize = 10;
const STATE_FOCUSED: usize = 12;
const STATE_ICONIFIED: usize = 15;
const STATE_MODAL: usize = 16;
const STATE_PRESSED: usize = 20;
const STATE_SELECTED: usize = 23;
const STATE_SENSITIVE: usize = 24;
const STATE_SHOWING: usize = 25;
const STATE_VISIBLE: usize = 30;

const ATSPI_NULL_PATH: &str = "/org/a11y/atspi/null";

type ObjRef = (String, OwnedObjectPath);
type NodeKey = (Arc<str>, OwnedObjectPath);

/// AT-SPI2 `org.a11y.atspi.Cache.GetItems()` item with explicit child references (`a(so)`).
type RawCacheItemChildren = (
    ObjRef,      // accessible object
    ObjRef,      // application
    ObjRef,      // parent
    Vec<ObjRef>, // children
    Vec<String>, // interfaces
    String,      // name
    u32,         // role
    String,      // description
    Vec<u32>,    // states
);

/// AT-SPI2 `org.a11y.atspi.Cache.GetItems()` item with `(index_in_parent, child_count)` (`ii`).
type RawCacheItemIndexed = (
    ObjRef,      // accessible object
    ObjRef,      // application
    ObjRef,      // parent
    i32,         // index_in_parent
    i32,         // child_count
    Vec<String>, // interfaces
    String,      // name
    u32,         // role
    String,      // description
    Vec<u32>,    // states
);

static A11Y_ENABLE_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Best-effort, once per process (retried until a call succeeds): set `org.a11y.Status.IsEnabled =
/// true` on the session bus so toolkits (Chromium/Electron, Qt) that watch this flag start exposing
/// their accessibility tree. Errors are logged to stderr only.
async fn enable_a11y_status(session: &zbus::Connection) {
    if A11Y_ENABLE_ATTEMPTED.load(Ordering::Acquire) {
        return;
    }
    let res = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.a11y.Status", "IsEnabled", Value::from(true)),
        )
        .await;
    match res {
        Ok(_) => {
            A11Y_ENABLE_ATTEMPTED.store(true, Ordering::Release);
        }
        Err(err) => {
            eprintln!("linux-desktop-mcp: could not set org.a11y.Status.IsEnabled: {err}");
        }
    }
}

/// Read `org.a11y.Status.IsEnabled` from the session bus (`None` if unreadable).
pub async fn read_a11y_status_enabled(session: &zbus::Connection) -> Option<bool> {
    let reply = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.Status", "IsEnabled"),
        )
        .await
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    bool::try_from(val).ok()
}

/// Persistent pure-Rust AT-SPI2 D-Bus client (`zbus` over Tokio).
#[derive(Clone)]
pub struct A11yClient {
    conn: zbus::Connection,
    /// App buses already asked (via the registry) to emit events, see [`Self::watch_app_events`].
    event_apps: Arc<std::sync::Mutex<HashSet<String>>>,
    /// Popup menus apps show outside their child list (Qt), see [`Self::track_popups`].
    popups: events::PopupMap,
    popup_apps: Arc<std::sync::Mutex<HashSet<String>>>,
    /// When each window was first snapshotted (see [`PAGE_WAIT`]).
    first_seen: Arc<std::sync::Mutex<HashMap<String, Instant>>>,
    page_titles: Arc<std::sync::Mutex<PageTitles>>,
    /// Fields written to, by `(bus, path)`, see [`WRITE_CATCH_UP`].
    last_writes: Arc<std::sync::Mutex<HashMap<(String, String), LastWrite>>>,
}

/// How long a write waits for the app to report the text written to the same field before.
///
/// A hidden Firefox notices late that a field changed, and works out what to replace, or where to
/// insert, from the old text: writing again meanwhile garbles the field.
const WRITE_CATCH_UP: Duration = Duration::from_secs(2);
/// How long a write is remembered for that.
const WRITE_MEMORY: Duration = Duration::from_secs(600);

/// A form field's contents and state, see [`A11yClient::field_state`].
#[derive(Debug, Clone, Default)]
pub struct FieldState {
    pub name: String,
    pub text: Option<String>,
    pub value: Option<f64>,
    /// The selected child of the first child list (a dropdown's option).
    pub chosen: Option<String>,
    pub checked: bool,
    pub enabled: bool,
}

/// Lengths of a field's text around a write to it.
#[derive(Debug, Clone, Copy)]
struct LastWrite {
    at: Instant,
    before: i32,
    after: i32,
    /// It left the caret at the end of the text.
    at_end: bool,
}

impl LastWrite {
    /// Whether an app that reports `now` has not noticed the write yet. Texts of the same length
    /// can't be told apart, and don't need to be: the lengths are what goes wrong.
    fn unnoticed(&self, now: i32) -> bool {
        now == self.before && now != self.after
    }
}

/// The title each browser window had when its page was last found, and the tab selected then.
///
/// On a hidden workspace Firefox renames a page's document late, so after the page changes its title
/// [`is_active_tab_document`] fails: the document still goes by the title found here. Only while
/// the same tab is selected, or another tab's page would be taken for this one.
#[derive(Default)]
struct PageTitles(HashMap<String, (String, Vec<(String, String)>)>);

impl PageTitles {
    /// `title` led to the page of `window` in the walk that gave `elements`.
    fn found(&mut self, window: &str, title: &str, elements: &ElementMap) {
        if self.0.len() >= 64 && !self.0.contains_key(window) {
            self.0.clear();
        }
        let tabs = Self::selected_tabs(elements).collect();
        self.0.insert(window.to_string(), (title.to_string(), tabs));
    }

    /// Another title to look for the page of `window` by, when `title` led to none.
    fn other(&self, window: &str, title: &str, elements: &ElementMap) -> Option<String> {
        let (old, tabs) = self.0.get(window)?;
        (old != title && Self::selected_tabs(elements).any(|t| tabs.contains(&t)))
            .then(|| old.clone())
    }

    fn selected_tabs(elements: &ElementMap) -> impl Iterator<Item = (String, String)> + '_ {
        elements
            .elements()
            .iter()
            .filter(|e| e.role == "page tab" && e.checked)
            .map(|e| (e.bus.clone(), e.path.clone()))
    }
}

/// Output of an AT-SPI2 window snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotResult {
    pub matched_app: Option<String>,
    pub visited_nodes: usize,
    pub elements: ElementMap,
    /// For a Gecko (Firefox) window: how many elements its web documents held. Zero usually
    /// means the page is still being built (right after launch or navigation).
    pub page_nodes: Option<usize>,
    /// Web-document elements left out because they lie outside the visible area (scrolled away,
    /// or not laid out on a hidden workspace).
    pub offscreen_page_nodes: usize,
    /// Measured time (ms) spent waiting for a young browser page to build after launch, if any.
    pub page_build_ms: Option<u64>,
    /// What ended the walk before it had seen the whole window, if anything did.
    pub incomplete: Option<&'static str>,
}

impl SnapshotResult {
    /// A browser window whose page shows no content yet.
    pub fn empty_page(&self) -> bool {
        self.page_nodes == Some(0)
    }
}

/// Roles that can open a modal scope (`STATE_MODAL` + showing).
fn is_modal_role(role: &str) -> bool {
    matches!(role, "dialog" | "alert" | "file chooser")
}

/// Document roles inside which ARIA `role="alert"` is a non-modal live region rather than a
/// window-blocking dialog.
fn is_document_role(role: &str) -> bool {
    matches!(
        role,
        "document web" | "document frame" | "document email" | "document text"
    )
}

/// Decide whether a node opens a modal scope.
///
/// - libadwaita's `AdwAlertDialog` is an in-window `alert` without `STATE_MODAL` outside any
///   document, so `!in_document && role == "alert"` still opens a modal scope when showing.
/// - Inside documents (`in_document`), ARIA `role="alert"` is a non-modal toast/banner unless
///   `STATE_MODAL` is explicitly set.
/// - Gecko (`lenient_showing`) may omit `STATE_SHOWING` on modal dialogs, so `STATE_VISIBLE`
///   suffices when `lenient_showing && has_state(states, STATE_MODAL)`.
fn opens_modal_scope(role: &str, states: &[u32], in_document: bool, lenient_showing: bool) -> bool {
    if !is_modal_role(role) {
        return false;
    }
    let has_modal = has_state(states, STATE_MODAL);
    // libadwaita alert dialogs lack STATE_MODAL; Gecko's chrome `alert`s are non-modal banners
    // (e.g. "You're signed out"), so Gecko needs STATE_MODAL.
    let is_modal = has_modal || (role == "alert" && !in_document && !lenient_showing);
    if !is_modal {
        return false;
    }
    has_state(states, STATE_SHOWING)
        || (lenient_showing && has_modal && has_state(states, STATE_VISIBLE))
}

/// Full (untruncated) readout of one element, see [`A11yClient::element_text`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ElementText {
    pub name: String,
    pub text: Option<String>,
    pub value: Option<f64>,
    /// For an element without text of its own (a table row, list item, card): its descendants'
    /// names in order, e.g. a row's cells.
    pub contents: Option<String>,
}

impl ElementText {
    /// Plain-text report, each field capped at `max_chars` characters.
    pub fn format(&self, max_chars: usize) -> String {
        fn cap(s: &str, max: usize) -> String {
            if s.chars().count() <= max {
                s.to_string()
            } else {
                let mut out: String = s.chars().take(max).collect();
                out.push('…');
                out
            }
        }
        let mut out = format!("name: {}", cap(&self.name, max_chars));
        if let Some(t) = &self.text {
            out.push_str("\ntext: ");
            out.push_str(&cap(t, max_chars));
        }
        if let Some(v) = self.value {
            out.push_str("\nvalue: ");
            out.push_str(&format_number(v));
        }
        if let Some(c) = &self.contents {
            out.push_str("\ncontents: ");
            out.push_str(&cap(c, max_chars));
        }
        out
    }
}

/// One element's state as the action journal records it (see [`A11yClient::element_brief`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ElemBrief {
    pub name: String,
    pub text: Option<String>,
    pub value: Option<f64>,
    pub checked: bool,
    pub selected: bool,
    pub expanded: Option<bool>,
    /// A dropdown's chosen option (read from its list's `Selection`).
    pub chosen: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct SnapshotLimits {
    max_elements: usize,
    max_depth: usize,
    deadline: Instant,
    /// Also keep web-document elements outside the visible area (marked `offscreen`): name
    /// targets reach them, and their AT-SPI actions work without scrolling.
    offscreen: bool,
}

/// Roles that take typed text even without an `Editable` marker.
fn is_text_input_role(role: &str) -> bool {
    matches!(
        role,
        "entry" | "password text" | "terminal" | "autocomplete" | "spin button"
    ) || is_document_role(role)
}

/// Whether one cached element, when focused, is a place typed text can go.
fn is_editable_focus(role: &str, states: &[u32], interfaces: &[String]) -> bool {
    is_text_input_role(role)
        || has_state(states, STATE_EDITABLE)
        || interfaces.iter().any(|i| i.ends_with("EditableText"))
}

/// `Some(true)` when a focused item is editable, `Some(false)` when only non-editable items are
/// focused, `None` when nothing (showing) is focused.
fn focus_editable_in<'a>(items: impl Iterator<Item = &'a CachedItem>) -> Option<bool> {
    let mut any_focused = false;
    for it in items {
        if !has_state(&it.states, STATE_FOCUSED) || has_state(&it.states, STATE_DEFUNCT) {
            continue;
        }
        any_focused = true;
        if is_editable_focus(&role_name_from_id(it.role), &it.states, &it.interfaces) {
            return Some(true);
        }
    }
    any_focused.then_some(false)
}

/// Priority order of AT-SPI action names tried by `desktop_press` when no `action` arg is given.
pub const PREFERRED_PRESS_ACTIONS: &[&str] = &[
    "click", "press", "activate", "jump", "open", "toggle", "check", "uncheck", "select",
];

/// Length argument for `org.a11y.atspi.EditableText.InsertText(position, text, length)`.
///
/// GTK3 (`at-spi2-atk`) and GTK4 expect UTF-8 byte length (passing char count truncates or drops
/// multi-byte text), whereas Qt5/Qt6's `AtSpiAdaptor` interprets `length` as UTF-16 code units
/// (`QString` length) and over-reads adjacent memory when given UTF-8 byte length.
fn insert_text_len(text: &str, toolkit_name: Option<&str>) -> std::result::Result<i32, String> {
    let raw = if text.is_ascii() {
        text.len()
    } else if toolkit_name.is_some_and(|t| t.eq_ignore_ascii_case("qt")) {
        text.encode_utf16().count()
    } else {
        text.len()
    };
    i32::try_from(raw).map_err(|_| "text too long".to_string())
}

/// Mechanism used when an AT-SPI background/named press succeeds without pointer input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PressViaAtspi {
    Action(String),
    Selection,
}

/// Roles that represent selectable items inside a `Selection` container (`list`, `tree`, `table`,
/// `page tab list`, `menu`, `combo box`).
pub fn is_selectable_item_role(role: &str) -> bool {
    matches!(
        role,
        "list item"
            | "tree item"
            | "table row"
            | "table cell"
            | "page tab"
            | "menu item"
            | "check menu item"
            | "radio menu item"
    )
}

/// Choose an AT-SPI action `(index, matched_name)` from `actions` (indexed `0..actions.len()`).
///
/// - With `explicit`: case-insensitive match on trimmed action name; returns `Err` listing the
///   available action names when no action matches.
/// - Without `explicit`: picks the highest-priority name from [`PREFERRED_PRESS_ACTIONS`] present
///   in `actions` (case-insensitive), or `Ok(None)` if none matches.
pub fn choose_press_action(
    actions: &[String],
    explicit: Option<&str>,
    role: Option<&str>,
) -> std::result::Result<Option<(i32, String)>, String> {
    if let Some(want_raw) = explicit {
        let want = want_raw.trim();
        if want.is_empty() {
            return Err("`action` must not be empty".to_string());
        }
        if let Some((idx, found)) = actions
            .iter()
            .enumerate()
            .find(|(_, name)| name.trim().eq_ignore_ascii_case(want))
        {
            return Ok(Some((idx as i32, found.trim().to_string())));
        }
        let non_empty: Vec<&str> = actions
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if non_empty.is_empty() {
            return Err(format!(
                "AT-SPI action `{want}` not found (element exposes no AT-SPI actions)"
            ));
        }
        let hint = if role.is_some_and(|r| r.eq_ignore_ascii_case("combo box")) {
            "; to pick a dropdown option, desktop_type the option's name with this dropdown's \
             element_id (works in the background, no focus needed)"
        } else {
            ""
        };
        return Err(format!(
            "AT-SPI action `{want}` not found (available actions: {}){hint}",
            non_empty.join(", ")
        ));
    }

    for &pref in PREFERRED_PRESS_ACTIONS {
        if let Some((idx, found)) = actions
            .iter()
            .enumerate()
            .find(|(_, name)| name.trim().eq_ignore_ascii_case(pref))
        {
            return Ok(Some((idx as i32, found.trim().to_string())));
        }
    }
    // Qt menus and menu-bar items expose only "Show Menu": use it for menu roles, never for
    // other widgets (where it would open a context menu).
    if role.is_some_and(is_menu_role) {
        let norm = |s: &str| s.trim().replace([' ', '_', '-'], "").to_ascii_lowercase();
        if let Some((idx, found)) = actions
            .iter()
            .enumerate()
            .find(|(_, name)| norm(name) == "showmenu")
        {
            return Ok(Some((idx as i32, found.trim().to_string())));
        }
    }
    Ok(None)
}

/// Button names that submit the text field next to them (see `press_submit_near`).
fn is_submit_name(name: &str) -> bool {
    // Exact names only: a prefix match took Firefox's "Search and manage tabs" for the
    // address bar's submit button.
    let n = name.trim().trim_end_matches(['.', '!']).to_lowercase();
    ["search", "submit", "go", "send", "ok", "find"].contains(&n.as_str())
}

/// Roles whose "Show Menu" action is their primary action.
fn is_menu_role(role: &str) -> bool {
    matches!(role, "menu" | "menu item" | "menu bar item")
}

/// A GTK combo box's open popup, as read by [`A11yClient::combo_popup_info`].
#[derive(Debug, Clone)]
pub struct ComboPopup {
    pub combo_bus: String,
    pub combo_path: String,
    /// Names of the enabled, visible items, in popup order.
    pub names: Vec<String>,
    /// Index of the requested item in `names`.
    pub target: usize,
}

#[derive(Debug, Clone)]
struct NodeRef {
    bus_name: Arc<str>,
    path: OwnedObjectPath,
    depth: usize,
    /// Nearest ancestor that became an element (index into the element list).
    parent_el: Option<usize>,
    /// Innermost enclosing modal dialog (index into the modal list).
    modal: Option<usize>,
    /// The owning toolkit never sets `STATE_SHOWING` (Gecko), so only `STATE_VISIBLE` is required.
    lenient_showing: bool,
    /// Whether this node lies inside a web/email/text document.
    in_document: bool,
    /// Visible region (screen coordinates) imposed by the nearest scrollable ancestor.
    clip: Option<Rect>,
    /// Screen rect of the toplevel (window) this node lives in. Toolkits report extents relative
    /// to the node's OWN toplevel, so a dialog's elements must be shifted by the dialog's origin,
    /// never by the origin of whichever window was picked for the walk.
    origin: Option<Rect>,
    /// Title of the window being walked (`None` for all-windows walks): identifies Gecko's active
    /// tab when the window is on a hidden workspace (see [`gecko_unshown_tab`]).
    window_title: Option<Arc<str>>,
}

#[derive(Debug)]
struct NodeData {
    node: NodeRef,
    role: Cow<'static, str>,
    name: String,
    states: Vec<u32>,
    children: Vec<ObjRef>,
    extents: Option<Rect>,
    value: Option<String>,
}

#[derive(Debug, Clone)]
struct Depth1Candidate {
    role: Cow<'static, str>,
    name: String,
    states: Vec<u32>,
}

#[derive(Debug)]
struct CachedItem {
    bus: Arc<str>,
    path: OwnedObjectPath,
    children: Vec<NodeKey>,
    interfaces: Vec<String>,
    name: String,
    role: u32,
    description: String,
    states: Vec<u32>,
    declared_child_count: Option<usize>,
}

#[derive(Debug)]
struct CacheCandidate {
    bus: Arc<str>,
    path: OwnedObjectPath,
    role: Cow<'static, str>,
    name: String,
    states: Vec<u32>,
    depth: usize,
    parent_cand: Option<usize>,
    modal: Option<usize>,
    needs_text_name: bool,
    fetch_value: ValueFetchKind,
    lenient_showing: bool,
    /// Nearest scrollable ancestor candidate (index into the candidate list).
    clip_cand: Option<usize>,
    /// Scroll container kept only to supply its rect as a clip region (never an element).
    clip_only: bool,
    /// Screen rect of the toplevel this candidate lives in (see [`NodeRef::origin`]).
    origin: Option<Rect>,
    /// Inside a web document.
    in_document: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueFetchKind {
    None,
    TextPrefix,
    SliderReadout,
    SpinNumber,
}

struct CacheFetchTask {
    bus: Arc<str>,
    path: OwnedObjectPath,
    coord_type: u32,
    needs_text_name: bool,
    fetch_value: ValueFetchKind,
    lenient_showing: bool,
}

#[derive(Debug)]
struct CacheDynamicData {
    extents: Option<Rect>,
    text_name: Option<String>,
    value: Option<String>,
}

impl A11yClient {
    /// Discover the session AT-SPI2 bus address via `org.a11y.Bus.GetAddress` and
    /// open a persistent `zbus::Connection` to it.
    pub async fn connect() -> Result<Self> {
        let session = match crate::screen::active() {
            Some(env) => {
                zbus::connection::Builder::address(env.bus_address().as_str())?
                    .build()
                    .await
            }
            None => zbus::Connection::session().await,
        }
        .context("Failed to connect to session D-Bus")?;

        enable_a11y_status(&session).await;

        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .await
            .context("Failed to query org.a11y.Bus.GetAddress")?;

        let addr: String = reply
            .body()
            .deserialize()
            .context("Invalid org.a11y.Bus.GetAddress reply")?;

        if addr.trim().is_empty() {
            bail!("org.a11y.Bus returned an empty address");
        }

        let conn = zbus::connection::Builder::address(addr.as_str())
            .with_context(|| format!("Malformed AT-SPI2 address `{addr}`"))?
            .build()
            .await
            .with_context(|| format!("Failed to connect to AT-SPI2 bus `{addr}`"))?;

        Ok(Self {
            conn,
            event_apps: Arc::default(),
            popups: Arc::default(),
            popup_apps: Arc::default(),
            first_seen: Arc::default(),
            page_titles: Arc::default(),
            last_writes: Arc::default(),
        })
    }

    /// Start listening to `bus`'s AT-SPI events (registering them with the registry the first
    /// time), for [`events::EventWatch::settle`] after a background action. `None` if the
    /// subscription fails; callers then fall back to a fixed wait.
    pub async fn watch_app_events(&self, bus: &str) -> Option<events::EventWatch> {
        if !self.ensure_app_events(bus).await {
            return None;
        }
        events::EventWatch::start(&self.conn, bus).await
    }

    /// Start forwarding AT-SPI UI change events (`ChildrenChanged`, `StateChanged`, `TextChanged`,
    /// `BoundsChanged`, `PropertyChange`, `Window:*`) into `tx` for `settle: "auto"`.
    /// When `bus` is `Some`, registers events for that app and scopes to it.
    pub async fn watch_change_events(
        &self,
        bus: Option<&str>,
        tx: tokio::sync::mpsc::Sender<()>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if let Some(b) = bus {
            if !self.ensure_app_events(b).await {
                return None;
            }
        } else {
            let _ = self.ensure_global_events().await;
        }
        events::spawn_atspi_change_watcher(&self.conn, bus, tx).await
    }

    /// Ensure global AT-SPI object/window events are registered when no specific app bus is known.
    async fn ensure_global_events(&self) -> bool {
        self.ensure_app_events("").await
    }

    /// Register `bus`'s events with the registry once (apps only emit registered events).
    async fn ensure_app_events(&self, bus: &str) -> bool {
        let first = self
            .event_apps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bus.to_string());
        if first && !events::register_app_events(&self.conn, bus).await {
            self.event_apps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(bus);
            return false;
        }
        true
    }

    /// Start following `bus`'s popup menus (once per app) and return the ones showing now.
    /// Qt creates popup menus as children of the application without listing them in its
    /// children, so only their `showing` events reveal them.
    async fn track_popups(&self, bus: &str) -> Vec<String> {
        let first = self
            .popup_apps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bus.to_string());
        if first && self.ensure_app_events(bus).await {
            events::spawn_popup_tracker(self.conn.clone(), bus.to_string(), self.popups.clone());
        }
        self.popups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(bus)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Walk the live AT-SPI2 tree for the target/focused window (or all apps if `window` is `None`),
    /// preserving deterministic BFS order (`e1..eN`), pruning hidden subtrees before fetching
    /// children, and bounding total wall-clock time so stalled apps never freeze the server.
    pub async fn snapshot_window(
        &self,
        window: Option<&WindowInfo>,
        max_elements: usize,
        max_depth: usize,
    ) -> Result<SnapshotResult> {
        self.snapshot_window_in(window, &[], max_elements, max_depth)
            .await
    }

    /// Like [`Self::snapshot_window`], but `all_windows` (every mapped window) lets the walk give
    /// each toplevel of the matched app its own origin, so a child dialog's elements are placed
    /// correctly even when the main window was the one picked.
    pub async fn snapshot_window_in(
        &self,
        window: Option<&WindowInfo>,
        all_windows: &[WindowInfo],
        max_elements: usize,
        max_depth: usize,
    ) -> Result<SnapshotResult> {
        // Not a target walk: wait for a young page, list only what is on screen.
        self.snapshot_window_opts(window, all_windows, max_elements, max_depth, false)
            .await
    }

    /// [`Self::snapshot_window_in`] for name-target and wait walks (`for_targets`): no wait for
    /// a young window's page (those walks poll on their own; waiting made each poll ~3 s), and
    /// web-document elements outside the visible area are kept, marked `offscreen`.
    pub async fn snapshot_window_opts(
        &self,
        window: Option<&WindowInfo>,
        all_windows: &[WindowInfo],
        max_elements: usize,
        max_depth: usize,
        for_targets: bool,
    ) -> Result<SnapshotResult> {
        self.snapshot_window_with_page_wait(
            window,
            all_windows,
            max_elements,
            max_depth,
            for_targets,
            None,
        )
        .await
    }

    /// Like [`Self::snapshot_window_opts`], with an optional learned upper bound for the young-page
    /// stabilization wait (from [`crate::profiles::ProfileStore`]).
    pub async fn snapshot_window_with_page_wait(
        &self,
        window: Option<&WindowInfo>,
        all_windows: &[WindowInfo],
        max_elements: usize,
        max_depth: usize,
        for_targets: bool,
        learned_page_wait: Option<Duration>,
    ) -> Result<SnapshotResult> {
        let wait_young = !for_targets;
        let tops = toplevel_origins(window, all_windows);
        // A popup window of the same process (Qt menus are separate toplevels): its rect is the
        // origin of the popup's window-relative extents.
        let popup_origin = window.and_then(|w| {
            let mut c = all_windows
                .iter()
                .filter(|o| o.id != w.id && o.pid.is_some() && o.pid == w.pid);
            match (c.next(), c.next()) {
                (Some(only), None) => Some(only.rect),
                _ => None,
            }
        });
        let walk_as = |page_title: Option<String>| {
            tokio::time::timeout(
                SNAPSHOT_TIMEOUT,
                self.snapshot_window_inner(
                    window,
                    &tops,
                    popup_origin,
                    SnapshotLimits {
                        max_elements,
                        max_depth,
                        deadline: Instant::now() + SOFT_SNAPSHOT_DEADLINE,
                        offscreen: for_targets,
                    },
                    page_title,
                ),
            )
        };
        let walk = || async {
            let timed_out = "AT-SPI2 snapshot timed out (5s)";
            let result = walk_as(None).await.context(timed_out)??;
            let Some((w, pages)) = window.zip(result.page_nodes) else {
                return Ok::<_, anyhow::Error>(result);
            };
            let titles = || self.page_titles.lock().unwrap_or_else(|e| e.into_inner());
            if pages > 0 {
                titles().found(&w.id, &w.title, &result.elements);
                return Ok(result);
            }
            let other = titles().other(&w.id, &w.title, &result.elements);
            if let Some(title) = other
                && let Ok(Ok(again)) = walk_as(Some(title)).await
                && again.page_nodes.unwrap_or(0) > 0
            {
                return Ok(again);
            }
            if let Some(name) = self.only_page_name(&result.elements).await
                && let Ok(Ok(again)) = walk_as(Some(name)).await
                && again.page_nodes.unwrap_or(0) > 0
            {
                return Ok(again);
            }
            Ok(result)
        };
        let mut result = walk().await?;
        // Firefox builds a freshly opened window's page a second or two after the window
        // appears: give a young window's empty page a little time instead of reporting
        // only the browser chrome.
        if let Some(w) = window.filter(|_| wait_young) {
            let young = {
                let mut seen = self.first_seen.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                seen.retain(|_, t| now.duration_since(*t) < Duration::from_secs(600));
                now.duration_since(*seen.entry(w.id.clone()).or_insert(now)) < PAGE_YOUNG
            };
            // Wait while the page is empty, then until two walks agree (Gecko names labels and
            // fields a moment after creating them).
            let max_wait = learned_page_wait
                .map(|d| d.clamp(Duration::from_millis(300), PAGE_WAIT))
                .unwrap_or(PAGE_WAIT);
            let wait_start = Instant::now();
            let until = wait_start + max_wait;
            let mut prev: Option<(usize, usize)> = None;
            let mut waited_for_page = false;
            while young && result.page_nodes.is_some() && Instant::now() < until {
                let now = (result.page_nodes.unwrap_or(0), result.elements.len());
                if now.0 > 0 && prev == Some(now) {
                    break;
                }
                prev = (now.0 > 0).then_some(now);
                waited_for_page = true;
                tokio::time::sleep(Duration::from_millis(300)).await;
                result = walk().await?;
            }
            if waited_for_page && result.page_nodes.unwrap_or(0) > 0 {
                result.page_build_ms = Some(wait_start.elapsed().as_millis() as u64);
            }
        }
        Ok(result)
    }

    /// The name of the page in a browser window without a known title for it: only if the window has
    /// a single tab and a single page, besides the "New Tab" page Firefox keeps loaded.
    async fn only_page_name(&self, elements: &ElementMap) -> Option<String> {
        let mut tabs = elements.elements().iter().filter(|e| e.role == "page tab");
        let (Some(tab), None) = (tabs.next(), tabs.next()) else {
            return None;
        };
        let fut = async {
            let bus = tab.bus.as_str();
            let mut frame = tab.path.clone();
            for _ in 0..DEFAULT_MAX_DEPTH {
                if get_role_name(&self.conn, bus, &frame).await.as_deref() == Some("frame") {
                    break;
                }
                frame = get_parent(&self.conn, bus, &frame).await?.1.to_string();
            }
            let mut queue = VecDeque::from([frame]);
            let mut seen = 0;
            let mut page = None;
            while let Some(path) = queue.pop_front() {
                seen += 1;
                if seen > 500 {
                    return None;
                }
                if get_role_name(&self.conn, bus, &path)
                    .await
                    .is_some_and(|r| is_document_role(&r))
                {
                    if !document_url(&self.conn, bus, &path)
                        .await?
                        .starts_with("about:")
                        && page
                            .replace(get_name(&self.conn, bus, &path).await)
                            .is_some()
                    {
                        return None;
                    }
                    continue;
                }
                let children = get_children(&self.conn, bus, &path).await.ok()?;
                queue.extend(children.into_iter().map(|(_, p)| p.to_string()));
            }
            page.filter(|name| !name.trim().is_empty())
        };
        tokio::time::timeout(Duration::from_secs(1), fut)
            .await
            .ok()?
    }

    async fn snapshot_window_inner(
        &self,
        window: Option<&WindowInfo>,
        tops: &[TopOrigin],
        popup_origin: Option<Rect>,
        limits: SnapshotLimits,
        page_title: Option<String>,
    ) -> Result<SnapshotResult> {
        let root_children = get_children(
            &self.conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
        )
        .await
        .context("Failed to list registered AT-SPI2 applications")?;

        let (mut start_nodes, matched_app) = self.select_target_apps(&root_children, window).await;
        if start_nodes.is_empty() {
            return Ok(SnapshotResult {
                matched_app,
                visited_nodes: 0,
                elements: ElementMap::default(),
                page_nodes: None,
                offscreen_page_nodes: 0,
                page_build_ms: None,
                incomplete: None,
            });
        }

        // A dialog can already exist in AT-SPI2 before the compositor lists its window (focus
        // lag right after it opened); then its origin is read from the dialog itself.
        let mut tops = tops.to_vec();
        if window.is_some() && start_nodes.len() == 1 {
            self.add_unlisted_dialog_origins(&start_nodes[0], &mut tops)
                .await;
        }

        let toolkits = futures_toolkits(&self.conn, &start_nodes).await;
        let mut inset_window = None;
        if let (Some(w), [app], [toolkit]) = (window, start_nodes.as_slice(), toolkits.as_slice())
            && let Some(inset) = frame_inset_fix(toolkit)
        {
            inset_window = self.undo_frame_insets(app, w, &mut tops, inset).await;
        }
        if let Some(w) = &inset_window {
            start_nodes[0].origin = Some(w.rect);
        }
        let window = inset_window.as_ref().or(window);
        let tops = tops.as_slice();
        for (node, toolkit) in start_nodes.iter_mut().zip(toolkits) {
            node.lenient_showing = toolkit_omits_showing(&toolkit);
            if let Some(title) = &page_title {
                node.window_title = Some(Arc::from(title.as_str()));
            }
        }

        // Popup menus the app shows outside its child list are walked as extra roots.
        let mut popup_nodes = Vec::new();
        if window.is_some() && start_nodes.len() == 1 {
            let app = &start_nodes[0];
            for path in self.track_popups(&app.bus_name).await {
                if let Ok(path) = OwnedObjectPath::try_from(path) {
                    // Qt reports popup extents at its own guess of the popup's position, not
                    // relative to the window the compositor gave it: anchor the popup's
                    // reported rect on that window and clip its items to it.
                    let (origin, clip) = match popup_origin {
                        Some(win) => {
                            let raw = get_extents(&self.conn, &app.bus_name, path.as_str(), 1)
                                .await
                                .unwrap_or(Rect::new(0, 0, win.width, win.height));
                            (Some(popup_anchor(raw, win)), Some(win))
                        }
                        None => (None, None),
                    };
                    popup_nodes.push(NodeRef {
                        bus_name: Arc::clone(&app.bus_name),
                        path,
                        depth: 1,
                        parent_el: None,
                        modal: None,
                        lenient_showing: app.lenient_showing,
                        in_document: false,
                        clip,
                        origin,
                        window_title: app.window_title.clone(),
                    });
                }
            }
        }
        if !popup_nodes.is_empty() {
            start_nodes.extend(popup_nodes);
            return Ok(self
                .snapshot_via_live_bfs(start_nodes, matched_app, window, tops, limits)
                .await);
        }

        // Fast path: for a single matched application, try `org.a11y.atspi.Cache.GetItems()`
        // (1 RTT for the entire tree) before falling back to live BFS.
        if start_nodes.len() == 1
            && let Some((visited_nodes, elements, doc_nodes, doc_hidden, incomplete)) = self
                .try_snapshot_via_cache(&start_nodes[0], window, tops, limits)
                .await
        {
            return Ok(SnapshotResult {
                matched_app,
                visited_nodes,
                elements,
                page_nodes: (start_nodes[0].lenient_showing && window.is_some())
                    .then_some(doc_nodes),
                offscreen_page_nodes: doc_hidden,
                page_build_ms: None,
                incomplete,
            });
        }

        Ok(self
            .snapshot_via_live_bfs(start_nodes, matched_app, window, tops, limits)
            .await)
    }

    /// Firefox can go on counting the margin of a drop shadow it no longer draws (sway tiles its
    /// window after it opened): its frame then starts at e.g. 20,20 inside its own window, and so
    /// does every element. Moves the origins in `tops` back by that much, and returns `window`
    /// with its rect moved if its own frame is affected. `inset` finds the new rect; for Qt it
    /// skips the titlebar that Qt draws itself ([`qt_titlebar_inset`]).
    async fn undo_frame_insets(
        &self,
        app: &NodeRef,
        window: &WindowInfo,
        tops: &mut [TopOrigin],
        inset: fn(Rect, Rect) -> Option<Rect>,
    ) -> Option<WindowInfo> {
        let frames = get_children(&self.conn, &app.bus_name, app.path.as_str())
            .await
            .ok()?;
        let title = window.title.trim().to_ascii_lowercase();
        let only = frames.len() == 1;
        let mut moved = None;
        for (bus, path) in frames.iter().filter(|(b, _)| !b.is_empty()) {
            let (name, raw) = tokio::join!(
                get_name(&self.conn, bus, path.as_str()),
                get_extents(&self.conn, bus, path.as_str(), 1),
            );
            let Some(raw) = raw else { continue };
            let key = name.trim().to_ascii_lowercase();
            for (_, rect) in tops.iter_mut().filter(|(t, _)| *t == key) {
                if let Some(r) = inset(raw, *rect) {
                    *rect = r;
                }
            }
            if (only || key == title)
                && let Some(rect) = inset(raw, window.rect)
            {
                moved = Some(WindowInfo {
                    rect,
                    ..window.clone()
                });
            }
        }
        moved
    }

    /// For showing dialog children of `app` that no listed window matches by title, query the
    /// dialog's own screen extents and add them to `tops`. Skipped for single-toplevel apps and
    /// for degenerate extents (Wayland-native toolkits report `0,0`).
    async fn add_unlisted_dialog_origins(&self, app: &NodeRef, tops: &mut Vec<TopOrigin>) {
        let Ok(children) = get_children(&self.conn, &app.bus_name, app.path.as_str()).await else {
            return;
        };
        if children.len() < 2 {
            return;
        }
        let mut set = JoinSet::new();
        for (bus, path) in children.into_iter().filter(|(b, _)| !b.is_empty()) {
            let conn = self.conn.clone();
            set.spawn(async move {
                tokio::time::timeout(NODE_CALL_TIMEOUT, async {
                    let (role, states, name) = tokio::join!(
                        get_role_name(&conn, &bus, path.as_str()),
                        get_state(&conn, &bus, path.as_str()),
                        get_name(&conn, &bus, path.as_str()),
                    );
                    let role = role?;
                    let key = name.trim().to_ascii_lowercase();
                    if !is_modal_role(&role) || key.is_empty() || !has_state(&states, STATE_SHOWING)
                    {
                        return None;
                    }
                    let r = get_extents(&conn, &bus, path.as_str(), 0).await?;
                    Some((key, r))
                })
                .await
                .ok()
                .flatten()
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Ok(Some((key, r))) = joined
                && let Some(r) = usable_screen_origin(r)
                && !tops.iter().any(|(t, _)| *t == key)
            {
                tops.push((key, r));
            }
        }
    }

    /// Try to snapshot a matched app via `org.a11y.atspi.Cache.GetItems()` on
    /// `/org/a11y/atspi/cache`. Returns `None` on any error, empty/incomplete cache, or uncached
    /// surviving subtree so the caller falls back seamlessly to live BFS.
    async fn try_snapshot_via_cache(
        &self,
        app_node: &NodeRef,
        window: Option<&WindowInfo>,
        tops: &[TopOrigin],
        limits: SnapshotLimits,
    ) -> Option<(usize, ElementMap, usize, usize, Option<&'static str>)> {
        #[cfg(debug_assertions)]
        if std::env::var_os("LINUX_DESKTOP_MCP_DEBUG_NO_CACHE").is_some() {
            return None;
        }
        let remaining = limits.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let cache = tokio::time::timeout(
            CACHE_CALL_TIMEOUT.min(remaining),
            fetch_app_cache(&self.conn, &app_node.bus_name),
        )
        .await
        .ok()??;

        let (candidates, modals, visited_nodes, doc_nodes) = cache_walk_candidates(
            &cache,
            app_node,
            window,
            tops,
            limits.max_depth,
            max_nodes(limits.max_elements),
        )?;
        let mut doc_hidden = 0usize;

        let window_rect = window.map(|w| w.rect);
        let coord_type: u32 = if window_rect.is_some() { 1 } else { 0 };
        let mut elements: Vec<UiElement> = Vec::with_capacity(limits.max_elements.min(256));
        let mut cand_to_el: Vec<Option<usize>> = vec![None; candidates.len()];
        let mut clips: Vec<Option<Rect>> = vec![None; candidates.len()];

        // Sliding-window concurrent fetch of dynamic data (`GetExtents`, text names, values)
        // strictly for the surviving actionable candidates, preserving deterministic BFS order.
        let mut set: JoinSet<(usize, CacheDynamicData)> = JoinSet::new();
        let mut ready: BTreeMap<usize, CacheDynamicData> = BTreeMap::new();
        let mut next_spawn = 0usize;
        let mut next_consume = 0usize;
        // Something was left out at the element limit (text stops at 75% of it).
        let mut capped = false;

        while elements.len() < limits.max_elements
            && Instant::now() < limits.deadline
            && (next_spawn < candidates.len() || !set.is_empty())
        {
            while set.len() < MAX_CONCURRENT_QUERIES
                && next_spawn < candidates.len()
                && Instant::now() < limits.deadline
            {
                let seq = next_spawn;
                next_spawn += 1;
                let cand = &candidates[seq];
                let conn = self.conn.clone();
                let task = CacheFetchTask {
                    bus: Arc::clone(&cand.bus),
                    path: cand.path.clone(),
                    coord_type,
                    needs_text_name: cand.needs_text_name,
                    fetch_value: cand.fetch_value,
                    lenient_showing: cand.lenient_showing,
                };
                set.spawn(async move {
                    let dyn_data = tokio::time::timeout(
                        NODE_CALL_TIMEOUT,
                        fetch_cache_candidate_dynamic(conn, task),
                    )
                    .await
                    .unwrap_or(CacheDynamicData {
                        extents: None,
                        text_name: None,
                        value: None,
                    });
                    (seq, dyn_data)
                });
            }

            if set.is_empty() {
                break;
            }

            let rem = limits.deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let joined = match tokio::time::timeout(rem, set.join_next()).await {
                Ok(Some(res)) => res,
                Ok(None) | Err(_) => break,
            };
            if let Ok((seq, dyn_data)) = joined {
                ready.insert(seq, dyn_data);
            }

            while let Some(dyn_data) = ready.remove(&next_consume) {
                let idx = next_consume;
                next_consume += 1;

                let cand = &candidates[idx];
                let parent_clip = cand.clip_cand.and_then(|c| clips[c]).or(cand.origin);
                if cand.clip_only {
                    if let Some(raw_rect) = dyn_data.extents {
                        clips[idx] = Some(narrow_clip(
                            parent_clip,
                            normalize_rect(raw_rect, cand.origin),
                        ));
                    } else {
                        clips[idx] = parent_clip;
                    }
                    continue;
                }
                let name = if cand.name.trim().is_empty() {
                    dyn_data.text_name.unwrap_or_default()
                } else {
                    cand.name.clone()
                };
                let parent_el = resolve_parent_el(&candidates, &cand_to_el, cand.parent_cand);
                // Inside a native scroll container (see the live walk).
                let in_scroll = cand.clip_cand.is_some();
                let cap = effective_element_cap(
                    &cand.role,
                    &name,
                    &elements,
                    parent_el,
                    limits.max_elements,
                );
                capped |= elements.len() >= cap && is_actionable_role(&cand.role, &name);
                if elements.len() < cap
                    && is_actionable_role(&cand.role, &name)
                    && let Some(rect) = dyn_data
                        .extents
                        .and_then(usable_extents)
                        .map(|r| normalize_rect(r, cand.origin))
                        .or_else(|| {
                            ((limits.offscreen && (cand.in_document || in_scroll))
                                || not_laid_out(Rect::default(), cand.lenient_showing, &name))
                            .then(Rect::default)
                        })
                {
                    let popup_item = is_combo_popup_item(&cand.role, parent_el, &elements);
                    let unlaid = not_laid_out(rect, cand.lenient_showing, &name);
                    let shown = unlaid
                        || (rect.is_non_empty()
                            && (popup_item
                                || (is_on_screen(rect, cand.origin)
                                    && mostly_visible(rect, parent_clip))));
                    let offscreen =
                        !shown && (cand.in_document || in_scroll || !cand.lenient_showing);
                    doc_hidden += usize::from(offscreen);
                    if shown || (offscreen && limits.offscreen) {
                        let el_idx = elements.len();
                        cand_to_el[idx] = Some(el_idx);
                        elements.push(build_ui_element(
                            el_idx,
                            &cand.bus,
                            cand.path.as_str(),
                            &cand.role,
                            &name,
                            &cand.states,
                            rect,
                            cand.depth,
                            dyn_data.value,
                            parent_el,
                            cand.modal,
                        ));
                        elements[el_idx].offscreen = offscreen || unlaid;
                        if elements.len() >= limits.max_elements {
                            break;
                        }
                    }
                }
            }
        }
        set.abort_all();
        let incomplete = if capped || elements.len() >= limits.max_elements {
            Some(AT_ELEMENT_LIMIT)
        } else if next_consume < candidates.len() {
            Some(AT_TIME_LIMIT)
        } else {
            (visited_nodes >= max_nodes(limits.max_elements)).then_some(AT_NODE_LIMIT)
        };

        Some((
            visited_nodes,
            ElementMap::from_elements(element_map::finalize(elements)).with_modals(modals),
            doc_nodes,
            doc_hidden,
            incomplete,
        ))
    }

    /// Sliding-window concurrent live BFS over AT-SPI2 nodes with cycle guard, depth-1
    /// multi-window filtering, deterministic BFS ordering, and soft deadline partial results.
    async fn snapshot_via_live_bfs(
        &self,
        start_nodes: Vec<NodeRef>,
        matched_app: Option<String>,
        window: Option<&WindowInfo>,
        tops: &[TopOrigin],
        limits: SnapshotLimits,
    ) -> SnapshotResult {
        let mut queue: VecDeque<NodeRef> = VecDeque::with_capacity(start_nodes.len());
        let mut visited: HashSet<NodeKey> = HashSet::with_capacity(start_nodes.len() * 4);
        let mut bus_pool: HashMap<String, Arc<str>> = HashMap::new();

        let start_nodes_lenient = start_nodes.iter().any(|n| n.lenient_showing);
        for node in start_nodes {
            bus_pool
                .entry(node.bus_name.as_ref().to_string())
                .or_insert_with(|| Arc::clone(&node.bus_name));
            if visited.insert((Arc::clone(&node.bus_name), node.path.clone())) {
                queue.push_back(node);
            }
        }

        let mut elements: Vec<UiElement> = Vec::with_capacity(limits.max_elements.min(256));
        let mut modals: Vec<String> = Vec::new();
        let mut visited_nodes = 0usize;
        let mut doc_nodes = 0usize;
        let mut doc_hidden = 0usize;
        let scrolled_out = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lenient = start_nodes_lenient;
        let window_rect = window.map(|w| w.rect);

        let mut set: JoinSet<(usize, Option<NodeData>)> = JoinSet::new();
        let mut ready: BTreeMap<usize, Option<NodeData>> = BTreeMap::new();
        let mut next_seq = 0usize;
        let mut next_consume = 0usize;
        // Something was left out at the element limit (text stops at 75% of it).
        let mut capped = false;

        while elements.len() < limits.max_elements
            && Instant::now() < limits.deadline
            && (!queue.is_empty() || !set.is_empty())
        {
            while set.len() < MAX_CONCURRENT_QUERIES
                && visited_nodes < max_nodes(limits.max_elements)
                && Instant::now() < limits.deadline
            {
                let Some(node) = queue.pop_front() else {
                    break;
                };
                let seq = next_seq;
                next_seq += 1;
                visited_nodes += 1;

                let conn = self.conn.clone();
                let want_children = node.depth < limits.max_depth;
                let has_window_rect = window_rect.is_some();
                let keep_scrolled = limits.offscreen;
                let scrolled_out = Arc::clone(&scrolled_out);
                set.spawn(async move {
                    let res = tokio::time::timeout(
                        NODE_CALL_TIMEOUT,
                        fetch_node_data(
                            conn,
                            node,
                            want_children,
                            has_window_rect,
                            keep_scrolled,
                            scrolled_out,
                        ),
                    )
                    .await
                    .ok()
                    .flatten();
                    (seq, res)
                });
            }

            if set.is_empty() {
                break;
            }

            let remaining = limits.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let joined = match tokio::time::timeout(remaining, set.join_next()).await {
                Ok(Some(res)) => res,
                Ok(None) | Err(_) => break,
            };
            if let Ok((seq, data)) = joined {
                ready.insert(seq, data);
            }

            while let Some(maybe_data) = ready.remove(&next_consume) {
                next_consume += 1;
                let Some(data) = maybe_data else {
                    continue;
                };

                let my_modal = if opens_modal_scope(
                    &data.role,
                    &data.states,
                    data.node.in_document,
                    data.node.lenient_showing,
                ) {
                    modals.push(truncate_clean(&data.name, MAX_NAME_CHARS));
                    Some(modals.len() - 1)
                } else {
                    data.node.modal
                };
                let mut child_parent = data.node.parent_el;

                let cap = effective_element_cap(
                    &data.role,
                    &data.name,
                    &elements,
                    data.node.parent_el,
                    limits.max_elements,
                );
                let node_origin = if data.node.depth == 1 {
                    origin_for(&data.name, tops, data.node.origin)
                } else {
                    data.node.origin
                };
                let node_clip = data.node.clip.or(node_origin);
                let mut child_clip = data.node.clip;
                if wants_clip(&data.role, data.node.in_document, data.node.lenient_showing)
                    && let Some(raw_rect) = data.extents
                {
                    child_clip = Some(narrow_clip(
                        node_clip,
                        normalize_rect(raw_rect, node_origin),
                    ));
                }
                if data.node.in_document && is_actionable_role(&data.role, &data.name) {
                    doc_nodes += 1;
                }
                // Inside a native scroll container: elements outside its viewport are scrolled
                // out, not gone (they still answer actions).
                let in_scroll = data.node.clip.is_some() && !data.node.lenient_showing;
                capped |= elements.len() >= cap && is_actionable_role(&data.role, &data.name);
                if elements.len() < cap
                    && is_actionable_role(&data.role, &data.name)
                    && let Some(rect) = data
                        .extents
                        .and_then(usable_extents)
                        .map(|r| normalize_rect(r, node_origin))
                        .or_else(|| {
                            ((limits.offscreen && (data.node.in_document || in_scroll))
                                || not_laid_out(
                                    Rect::default(),
                                    data.node.lenient_showing,
                                    &data.name,
                                ))
                            .then(Rect::default)
                        })
                {
                    let popup_item =
                        is_combo_popup_item(&data.role, data.node.parent_el, &elements);
                    let unlaid = not_laid_out(rect, data.node.lenient_showing, &data.name);
                    let shown = unlaid
                        || (rect.is_non_empty()
                            && (popup_item
                                || (is_on_screen(rect, node_origin)
                                    && mostly_visible(rect, data.node.clip))));
                    // Native toolkits only place a showing element outside the window by
                    // scrolling it out (Qt reports its scroll areas as plain fillers).
                    let offscreen = !shown
                        && (data.node.in_document || in_scroll || !data.node.lenient_showing);
                    doc_hidden += usize::from(offscreen);
                    if shown || (offscreen && limits.offscreen) {
                        let el_idx = elements.len();
                        child_parent = Some(el_idx);
                        elements.push(build_ui_element(
                            el_idx,
                            &data.node.bus_name,
                            data.node.path.as_str(),
                            &data.role,
                            &data.name,
                            &data.states,
                            rect,
                            data.node.depth,
                            data.value,
                            data.node.parent_el,
                            my_modal,
                        ));
                        elements[el_idx].offscreen = offscreen || unlaid;
                    }
                }

                if elements.len() >= limits.max_elements {
                    break;
                }

                if data.node.depth < limits.max_depth && !data.children.is_empty() {
                    let children_to_push = if data.node.depth == 0
                        && data.role == "application"
                        && data.children.len() > 1
                        && let Some(win) = window
                    {
                        filter_live_depth1_children(
                            &self.conn,
                            data.children,
                            win,
                            data.node.lenient_showing,
                            limits.deadline,
                        )
                        .await
                    } else {
                        data.children
                    };

                    let child_in_document = data.node.in_document || is_document_role(&data.role);
                    for (child_bus_raw, child_path) in children_to_push {
                        if child_bus_raw.is_empty() {
                            continue;
                        }
                        let child_bus =
                            intern_bus(&child_bus_raw, &data.node.bus_name, &mut bus_pool);
                        if !visited.insert((Arc::clone(&child_bus), child_path.clone())) {
                            continue;
                        }
                        queue.push_back(NodeRef {
                            bus_name: child_bus,
                            path: child_path,
                            depth: data.node.depth + 1,
                            parent_el: child_parent,
                            modal: my_modal,
                            lenient_showing: data.node.lenient_showing,
                            in_document: child_in_document,
                            clip: child_clip,
                            origin: node_origin,
                            window_title: data.node.window_title.clone(),
                        });
                    }
                }
            }
        }
        let incomplete = if capped || elements.len() >= limits.max_elements {
            Some(AT_ELEMENT_LIMIT)
        } else if next_consume < next_seq
            || (!queue.is_empty() && visited_nodes < max_nodes(limits.max_elements))
        {
            Some(AT_TIME_LIMIT)
        } else {
            (!queue.is_empty()).then_some(AT_NODE_LIMIT)
        };
        set.abort_all();

        SnapshotResult {
            matched_app,
            visited_nodes,
            elements: ElementMap::from_elements(element_map::finalize(elements))
                .with_modals(modals),
            page_nodes: (lenient && window.is_some()).then_some(doc_nodes),
            offscreen_page_nodes: doc_hidden
                + scrolled_out.load(std::sync::atomic::Ordering::Relaxed),
            page_build_ms: None,
            incomplete,
        }
    }

    /// Read the full accessible name, `Text` interface content (first `max_chars` chars) and
    /// `Value` interface `CurrentValue` of one element.
    pub async fn element_text(
        &self,
        bus: &str,
        path: &str,
        max_chars: usize,
    ) -> Result<ElementText> {
        // One extra char lets the caller tell whether the text was truncated.
        let limit = max_chars.saturating_add(1).min(i32::MAX as usize) as i32;
        let fut = async {
            tokio::join!(
                get_name(&self.conn, bus, path),
                get_text_prefix(&self.conn, bus, path, limit, true),
                get_value(&self.conn, bus, path)
            )
        };
        let (name, text, value) = tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .context("AT-SPI2 text read timed out (2s)")?;
        let text = text.filter(|t| !t.is_empty());
        let contents = if text.is_none() && value.is_none() {
            tokio::time::timeout(
                Duration::from_secs(2),
                self.descendant_names(bus, path, max_chars),
            )
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        Ok(ElementText {
            name,
            text,
            value,
            contents,
        })
    }

    /// Names of `(bus, path)`'s descendants in document order (depth <= 3, <= 80 nodes), skipping
    /// empty names and a name repeated by its own child (a cell named after its button).
    async fn descendant_names(&self, bus: &str, path: &str, max_chars: usize) -> Option<String> {
        let mut out: Vec<String> = Vec::new();
        let mut stack: Vec<(String, String, usize)> = vec![(bus.to_string(), path.to_string(), 0)];
        let mut visited = 0usize;
        let mut chars = 0usize;
        while let Some((b, p, depth)) = stack.pop() {
            visited += 1;
            if visited > 80 || chars > max_chars {
                break;
            }
            if depth > 0 {
                let name = get_name(&self.conn, &b, &p).await;
                let name = name.trim();
                if !name.is_empty() && out.last().is_none_or(|l| l != name) {
                    chars += name.len() + 3;
                    out.push(name.to_string());
                }
            }
            if depth < 3
                && let Ok(children) = get_children(&self.conn, &b, &p).await
            {
                for (cb, cp) in children.into_iter().rev() {
                    let cb = if cb.is_empty() { b.clone() } else { cb };
                    stack.push((cb, cp.as_str().to_string(), depth + 1));
                }
            }
        }
        (!out.is_empty()).then(|| out.join(" | "))
    }

    /// What a form field holds right now, asked of the app: `None` when it is gone.
    pub async fn field_state(&self, bus: &str, path: &str) -> Option<FieldState> {
        const MAX_FIELD_CHARS: i32 = 100_000;
        let fut = async {
            let states = get_state(&self.conn, bus, path).await;
            if states.is_empty() || has_state(&states, STATE_DEFUNCT) {
                return None;
            }
            // Asking for an interface an element lacks makes GTK3 log a warning each time.
            let ifaces = self.interfaces(bus, path).await;
            let has = |name: &str| ifaces.iter().any(|i| i.ends_with(name));
            let (name, text, value) = tokio::join!(
                get_name(&self.conn, bus, path),
                async {
                    if !has(".Text") {
                        return None;
                    }
                    get_text_prefix(&self.conn, bus, path, MAX_FIELD_CHARS, true).await
                },
                async {
                    if !has(".Value") {
                        return None;
                    }
                    get_value(&self.conn, bus, path).await
                }
            );
            let chosen = match self.chosen_option(bus, path).await {
                Some(option) => Some(option),
                None => self.dropdown_label(bus, path).await,
            };
            Some(FieldState {
                chosen,
                name: name.trim().to_string(),
                text,
                value,
                checked: has_state(&states, STATE_CHECKED) || has_state(&states, STATE_PRESSED),
                enabled: has_state(&states, STATE_ENABLED) || has_state(&states, STATE_SENSITIVE),
            })
        };
        tokio::time::timeout(Duration::from_secs(1), fut)
            .await
            .ok()
            .flatten()
    }

    /// What a GTK4 `GtkDropDown` shows: the label inside its toggle button.
    async fn dropdown_label(&self, bus: &str, path: &str) -> Option<String> {
        let toggle = self
            .find_roles_below(bus, path, &["toggle button"], 1, 8)
            .await
            .into_iter()
            .next()?;
        for (b, p, _) in self
            .find_roles_below(&toggle.0, &toggle.1, &["label"], 8, 40)
            .await
        {
            let name = get_name(&self.conn, &b, &p).await;
            if !name.trim().is_empty() {
                return Some(name.trim().to_string());
            }
        }
        None
    }

    /// `Value.CurrentValue` = `value` (spin buttons); false when the element refuses.
    pub async fn set_current_value(&self, bus: &str, path: &str, value: f64) -> bool {
        let body = (
            "org.a11y.atspi.Value",
            "CurrentValue",
            zbus::zvariant::Value::from(value),
        );
        let call = self.conn.call_method(
            Some(bus),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &body,
        );
        matches!(
            tokio::time::timeout(Duration::from_secs(2), call).await,
            Ok(Ok(_))
        )
    }

    /// A short state read of one element for the action journal: `None` when it is gone
    /// (defunct, or no longer answering).
    pub async fn element_brief(&self, bus: &str, path: &str) -> Option<ElemBrief> {
        let fut = async {
            let states = get_state(&self.conn, bus, path).await;
            if states.is_empty() || has_state(&states, STATE_DEFUNCT) {
                return None;
            }
            let (name, text, value) = tokio::join!(
                get_name(&self.conn, bus, path),
                get_text_prefix(&self.conn, bus, path, 81, true),
                get_value(&self.conn, bus, path)
            );
            let text = text.filter(|t| !t.is_empty());
            let chosen = if text.is_none() && value.is_none() {
                self.chosen_option(bus, path).await
            } else {
                None
            };
            Some(ElemBrief {
                chosen,
                name: name.split_whitespace().collect::<Vec<_>>().join(" "),
                text,
                value,
                checked: has_state(&states, STATE_CHECKED),
                selected: has_state(&states, STATE_SELECTED),
                expanded: if has_state(&states, STATE_EXPANDED) {
                    Some(true)
                } else if has_state(&states, STATE_COLLAPSED) {
                    Some(false)
                } else {
                    None
                },
            })
        };
        tokio::time::timeout(Duration::from_millis(600), fut)
            .await
            .ok()
            .flatten()
    }

    /// The selected child's name of `(bus, path)`'s first child list (a dropdown's option).
    async fn chosen_option(&self, bus: &str, path: &str) -> Option<String> {
        let children = get_children(&self.conn, bus, path).await.ok()?;
        let (lbus, lpath) = children.into_iter().next()?;
        let lbus = if lbus.is_empty() {
            bus.to_string()
        } else {
            lbus
        };
        let reply = self
            .conn
            .call_method(
                Some(lbus.as_str()),
                lpath.as_str(),
                Some("org.a11y.atspi.Selection"),
                "GetSelectedChild",
                &(0i32,),
            )
            .await
            .ok()?;
        let (cbus, cpath): (String, zbus::zvariant::OwnedObjectPath) =
            reply.body().deserialize().ok()?;
        let cbus = if cbus.is_empty() { lbus } else { cbus };
        let name = get_name(&self.conn, &cbus, cpath.as_str()).await;
        (!name.trim().is_empty()).then(|| name.trim().to_string())
    }

    /// Whether the object currently has `STATE_SHOWING` (`None` if it cannot be queried).
    pub async fn is_showing(&self, bus: &str, path: &str) -> Option<bool> {
        let states = tokio::time::timeout(Duration::from_secs(2), get_state(&self.conn, bus, path))
            .await
            .ok()?;
        if states.is_empty() || has_state(&states, STATE_DEFUNCT) {
            return None;
        }
        Some(has_state(&states, STATE_SHOWING))
    }

    /// If `path` is an item of a combo box's popup menu (item -> menu -> combo box), describe the
    /// popup: the combo's reference, the names of its enabled, visible menu items in order and
    /// this item's index among them. Read from AT-SPI2 parent/child links, which stay correct even
    /// though the popup's rects are not (and the snapshot may list only some of its items).
    /// `None` if the item is not in a combo popup or the chain cannot be read.
    pub async fn combo_popup_info(&self, bus: &str, path: &str) -> Option<ComboPopup> {
        let fut = async {
            let (menu_bus, menu_path) = get_parent(&self.conn, bus, path).await?;
            let (combo_bus, combo_path) =
                get_parent(&self.conn, &menu_bus, menu_path.as_str()).await?;
            if get_role_name(&self.conn, &combo_bus, combo_path.as_str()).await? != "combo box" {
                return None;
            }
            let siblings = get_children(&self.conn, &menu_bus, menu_path.as_str())
                .await
                .ok()?;
            let mut names = Vec::new();
            let mut target = None;
            for (sib_bus, sib_path) in siblings {
                let sib_bus = if sib_bus.is_empty() {
                    menu_bus.clone()
                } else {
                    sib_bus
                };
                let (role, states, name) = tokio::join!(
                    get_role_name(&self.conn, &sib_bus, sib_path.as_str()),
                    get_state(&self.conn, &sib_bus, sib_path.as_str()),
                    get_name(&self.conn, &sib_bus, sib_path.as_str())
                );
                let selectable = role.is_some_and(|r| {
                    matches!(
                        r.as_ref(),
                        "menu item" | "check menu item" | "radio menu item"
                    )
                }) && has_state(&states, STATE_SENSITIVE)
                    && has_state(&states, STATE_VISIBLE);
                if sib_bus == bus && sib_path.as_str() == path {
                    target = Some(names.len());
                    if !selectable {
                        return None;
                    }
                }
                if selectable {
                    names.push(name);
                }
            }
            Some(ComboPopup {
                combo_bus,
                combo_path: combo_path.to_string(),
                names,
                target: target?,
            })
        };
        tokio::time::timeout(Duration::from_secs(3), fut)
            .await
            .ok()?
    }

    /// Whether keyboard input would land in something that takes text: `Some(true)` if a focused
    /// element of `window`'s app is editable (entry, editable text, terminal, document...),
    /// `Some(false)` if elements are focused but none is, `None` if it cannot be told (app not
    /// found, no cache, nothing focused). One `Cache.GetItems` round trip, no tree walk.
    pub async fn focus_is_editable(&self, window: &WindowInfo) -> Option<bool> {
        let fut = async {
            let root_children = get_children(
                &self.conn,
                "org.a11y.atspi.Registry",
                "/org/a11y/atspi/accessible/root",
            )
            .await
            .ok()?;
            let (nodes, _) = self.select_target_apps(&root_children, Some(window)).await;
            let app = nodes.first()?;
            let cache = fetch_app_cache(&self.conn, &app.bus_name).await?;
            focus_editable_in(cache.values())
        };
        tokio::time::timeout(Duration::from_millis(400), fut)
            .await
            .ok()?
    }

    /// Query all action names exposed on `org.a11y.atspi.Action` for `(bus, path)` via
    /// `NActions` + `GetName(i)`, as libatspi does. Never `GetActions`: Firefox aborts on it for
    /// some native menu items (reproduced on "Manage Bookmarks", 4 of 4 crashes, while
    /// `GetName(i)` on the same item never crashed).
    /// Returns an empty `Vec` when the object does not implement `org.a11y.atspi.Action`.
    pub async fn list_actions(&self, bus: &str, path: &str) -> Vec<String> {
        let fut = async {
            let Ok(prop_reply) = self
                .conn
                .call_method(
                    Some(bus),
                    path,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.a11y.atspi.Action", "NActions"),
                )
                .await
            else {
                return Vec::new();
            };
            let n = prop_reply
                .body()
                .deserialize::<OwnedValue>()
                .ok()
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(0)
                .clamp(0, 64);
            let mut names = Vec::with_capacity(n as usize);
            for i in 0..n {
                let name = match self
                    .conn
                    .call_method(
                        Some(bus),
                        path,
                        Some("org.a11y.atspi.Action"),
                        "GetName",
                        &(i,),
                    )
                    .await
                {
                    Ok(r) => r.body().deserialize::<String>().unwrap_or_default(),
                    Err(_) => String::new(),
                };
                names.push(name);
            }
            names
        };
        tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .unwrap_or_default()
    }

    /// Execute AT-SPI2 `org.a11y.atspi.Action.DoAction(index)`.
    pub async fn do_action_index(&self, bus: &str, path: &str, index: i32) -> bool {
        // It may empty a field ("Send"): what was written there says nothing any more.
        self.last_writes().retain(|(b, _), _| b != bus);
        let body = (index,);
        let call = self.conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Action"),
            "DoAction",
            &body,
        );
        match tokio::time::timeout(Duration::from_secs(2), call).await {
            Ok(Ok(reply)) => reply.body().deserialize::<bool>().unwrap_or(false),
            _ => false,
        }
    }

    /// Select `(bus, path)` via `org.a11y.atspi.Selection.SelectChild(index)` on its parent.
    pub async fn select_child_in_parent(&self, bus: &str, path: &str) -> bool {
        let fut = async {
            let (parent_bus, parent_path) = get_parent(&self.conn, bus, path).await?;
            let idx = match get_index_in_parent(&self.conn, bus, path).await {
                Some(i) if i >= 0 => i,
                _ => {
                    let siblings = get_children(&self.conn, &parent_bus, parent_path.as_str())
                        .await
                        .ok()?;
                    siblings
                        .iter()
                        .position(|(sb, sp)| {
                            let sb = if sb.is_empty() {
                                parent_bus.as_str()
                            } else {
                                sb.as_str()
                            };
                            sb == bus && sp.as_str() == path
                        })
                        .and_then(|i| i32::try_from(i).ok())?
                }
            };
            let reply = self
                .conn
                .call_method(
                    Some(parent_bus.as_str()),
                    parent_path.as_str(),
                    Some("org.a11y.atspi.Selection"),
                    "SelectChild",
                    &(idx,),
                )
                .await
                .ok()?;
            reply.body().deserialize::<bool>().ok()
        };
        tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// `Selection.SelectChild(idx)` on `(bus, list)`, confirmed with `IsChildSelected`.
    async fn select_and_verify(&self, bus: &str, list: &str, idx: i32) -> bool {
        let call = |method: &'static str| async move {
            let reply = self
                .conn
                .call_method(
                    Some(bus),
                    list,
                    Some("org.a11y.atspi.Selection"),
                    method,
                    &(idx,),
                )
                .await
                .ok()?;
            reply.body().deserialize::<bool>().ok()
        };
        let fut = async {
            if call("SelectChild").await != Some(true) {
                return false;
            }
            // Firefox updates the selection a moment after answering SelectChild.
            for _ in 0..8 {
                if call("IsChildSelected").await == Some(true) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        };
        tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .unwrap_or(false)
    }

    /// An option of a closed dropdown (`<select>`: combo box > list/menu > option): select it with
    /// the list's `Selection` interface. Firefox's own `select` action on the option returns true
    /// but changes nothing while the dropdown is closed. `None` when `(bus, path)` is not such an
    /// option; `Some(verified)` otherwise.
    pub async fn select_combo_option(&self, bus: &str, path: &str) -> Option<bool> {
        let (pbus, ppath) = get_parent(&self.conn, bus, path).await?;
        let pbus = if pbus.is_empty() {
            bus.to_string()
        } else {
            pbus
        };
        let (gbus, gpath) = get_parent(&self.conn, &pbus, ppath.as_str()).await?;
        let gbus = if gbus.is_empty() { pbus.clone() } else { gbus };
        if get_role_name(&self.conn, &gbus, gpath.as_str())
            .await
            .as_deref()
            != Some("combo box")
        {
            return None;
        }
        let idx = get_index_in_parent(&self.conn, bus, path)
            .await
            .filter(|i| *i >= 0)?;
        Some(
            self.pick_combo_option(
                (&gbus, gpath.as_str()),
                (&pbus, ppath.as_str()),
                idx,
                (bus, path),
            )
            .await,
        )
    }

    /// Choose option `idx` of a dropdown's `list`. GTK3 options are menu items: `Selection` only
    /// highlights them (and reports success), their `click` is what commits the choice, also while
    /// the dropdown is closed. Everything else goes through `Selection`.
    async fn pick_combo_option(
        &self,
        combo: (&str, &str),
        list: (&str, &str),
        idx: i32,
        option: (&str, &str),
    ) -> bool {
        let is_menu = get_role_name(&self.conn, list.0, list.1).await.as_deref() == Some("menu");
        let click = if is_menu {
            self.action_index(option.0, option.1, "click").await
        } else {
            None
        };
        let Some(click) = click else {
            return self.select_and_verify(list.0, list.1, idx).await;
        };
        let want = get_name(&self.conn, option.0, option.1).await;
        let before = get_name(&self.conn, combo.0, combo.1).await;
        if !self.do_action_index(option.0, option.1, click).await {
            return false;
        }
        // The dropdown is named after its current choice, unless the app gave it a label.
        let mut now = before.clone();
        for _ in 0..10 {
            now = get_name(&self.conn, combo.0, combo.1).await;
            if now == want {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if now != before {
            return false;
        }
        // Unchanged: a label is fine, still showing another option is a failure.
        for (b, p) in get_children(&self.conn, list.0, list.1)
            .await
            .unwrap_or_default()
        {
            let b = if b.is_empty() { list.0 } else { b.as_str() };
            if get_name(&self.conn, b, p.as_str()).await == now {
                return false;
            }
        }
        true
    }

    /// Pick the option named `text` in a non-editable dropdown `(bus, combo)`: exact match
    /// (case-insensitive), else the only option containing it. Returns the chosen option's name.
    pub async fn select_combo_by_text(
        &self,
        bus: &str,
        combo: &str,
        text: &str,
    ) -> std::result::Result<String, String> {
        // Firefox fills a dropdown's option list lazily: the first read can come back empty or
        // the first selection not take, so one retry follows any failure but a clean miss.
        match self.select_combo_by_text_once(bus, combo, text).await {
            Err(e) if !e.starts_with("no single option") => {
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.select_combo_by_text_once(bus, combo, text).await
            }
            other => other,
        }
    }

    async fn select_combo_by_text_once(
        &self,
        bus: &str,
        combo: &str,
        text: &str,
    ) -> std::result::Result<String, String> {
        let want = text.trim().to_lowercase();
        let lists = get_children(&self.conn, bus, combo)
            .await
            .map_err(|e| format!("cannot read the dropdown's options: {e:#}"))?;
        let mut names_seen = Vec::new();
        for (lbus, lpath) in lists {
            let lbus = if lbus.is_empty() {
                bus.to_string()
            } else {
                lbus
            };
            let Ok(opts) = get_children(&self.conn, &lbus, lpath.as_str()).await else {
                continue;
            };
            let mut names = Vec::with_capacity(opts.len());
            for (obus, opath) in &opts {
                let obus = if obus.is_empty() {
                    lbus.as_str()
                } else {
                    obus.as_str()
                };
                names.push(get_name(&self.conn, obus, opath.as_str()).await);
            }
            let exact = names.iter().position(|n| n.trim().to_lowercase() == want);
            let pick = exact.or_else(|| {
                let mut hits = names
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| n.to_lowercase().contains(&want));
                match (hits.next(), hits.next()) {
                    (Some((i, _)), None) => Some(i),
                    _ => None,
                }
            });
            if let Some(i) = pick {
                let idx = i32::try_from(i).map_err(|_| "too many options".to_string())?;
                let (obus, opath) = &opts[i];
                let obus = if obus.is_empty() { &lbus } else { obus };
                let picked = self
                    .pick_combo_option(
                        (bus, combo),
                        (&lbus, lpath.as_str()),
                        idx,
                        (obus, opath.as_str()),
                    )
                    .await;
                if picked {
                    return Ok(names[i].trim().to_string());
                }
                return Err(format!(
                    "selecting option `{}` did not take (some dropdowns, e.g. Qt5 combo boxes, commit a choice only on a real click or Enter: that needs the window on a visible workspace)",
                    names[i].trim()
                ));
            }
            names_seen.extend(names.into_iter().filter(|n| !n.trim().is_empty()));
        }
        if names_seen.is_empty() {
            if let Some(r) = self.select_gtk4_dropdown(bus, combo, text).await {
                return r;
            }
            return Err("the dropdown exposes no options".to_string());
        }
        Err(format!(
            "no single option matches `{text}` (options: {})",
            names_seen.join(", ")
        ))
    }

    /// Nodes of `roles` under `(bus, path)` (breadth-first, bounded), as `(bus, path, role)`.
    async fn find_roles_below(
        &self,
        bus: &str,
        path: &str,
        roles: &[&str],
        max_depth: usize,
        mut budget: usize,
    ) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        let mut queue: VecDeque<(String, String, usize)> =
            VecDeque::from([(bus.to_string(), path.to_string(), 0)]);
        while let Some((b, p, depth)) = queue.pop_front() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            if depth > 0
                && let Some(role) = get_role_name(&self.conn, &b, &p).await
                && roles.contains(&role.as_ref())
            {
                out.push((b.clone(), p.clone(), role.into_owned()));
            }
            if depth < max_depth {
                for (cb, cp) in get_children(&self.conn, &b, &p).await.unwrap_or_default() {
                    let cb = if cb.is_empty() { b.clone() } else { cb };
                    queue.push_back((cb, cp.to_string(), depth + 1));
                }
            }
        }
        out
    }

    /// Index of the action named `name` on `(bus, path)`.
    async fn action_index(&self, bus: &str, path: &str, name: &str) -> Option<i32> {
        let actions = self.list_actions(bus, path).await;
        actions
            .iter()
            .position(|a| a == name)
            .and_then(|i| i32::try_from(i).ok())
    }

    /// GTK4 `GtkDropDown`: its options exist only while its popup is open, and selecting one
    /// in the popup's list does not commit it. Open the popup (the toggle's `click`), select the
    /// option (`Selection.SelectChild`), commit it (the popover's `default.activate`), and check
    /// the toggle now shows it. `None` when the dropdown is not built that way.
    async fn select_gtk4_dropdown(
        &self,
        bus: &str,
        combo: &str,
        text: &str,
    ) -> Option<std::result::Result<String, String>> {
        let toggle = self
            .find_roles_below(bus, combo, &["toggle button"], 1, 8)
            .await
            .into_iter()
            .next()?;
        let click = self.action_index(&toggle.0, &toggle.1, "click").await?;
        if !self.do_action_index(&toggle.0, &toggle.1, click).await {
            return None;
        }
        // The popup's list appears below the dropdown once it is open.
        let mut list = None;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let found = self
                .find_roles_below(bus, combo, &["list", "list box"], 12, 400)
                .await;
            let l = found.iter().find(|n| n.2 == "list").cloned();
            let commit = found.iter().find(|n| n.2 == "list box").cloned();
            if let (Some(l), Some(c)) = (l, commit) {
                list = Some((l, c));
                break;
            }
        }
        let Some((list, commit)) = list else {
            self.do_action_index(&toggle.0, &toggle.1, click).await;
            return None;
        };
        let select = |i: i32| {
            let list = &list;
            async move {
                let reply = self
                    .conn
                    .call_method(
                        Some(list.0.as_str()),
                        list.1.as_str(),
                        Some("org.a11y.atspi.Selection"),
                        "SelectChild",
                        &(i,),
                    )
                    .await
                    .ok()?;
                reply.body().deserialize::<bool>().ok()
            }
        };
        let commit_action = self
            .action_index(&commit.0, &commit.1, "default.activate")
            .await;
        // Close the popup without changing the choice: commit the option already selected
        // (clicking the toggle again does not close a GTK4 popover).
        let close = || async {
            for i in 0..64i32 {
                let reply = self
                    .conn
                    .call_method(
                        Some(list.0.as_str()),
                        list.1.as_str(),
                        Some("org.a11y.atspi.Selection"),
                        "IsChildSelected",
                        &(i,),
                    )
                    .await;
                let Ok(reply) = reply else { break };
                if reply.body().deserialize::<bool>().unwrap_or(false) {
                    if select(i).await == Some(true)
                        && let Some(a) = commit_action
                    {
                        self.do_action_index(&commit.0, &commit.1, a).await;
                    }
                    return;
                }
            }
        };
        let want = text.trim().to_lowercase();
        let items = get_children(&self.conn, &list.0, &list.1)
            .await
            .unwrap_or_default();
        let mut names = Vec::with_capacity(items.len());
        for (ib, ip) in &items {
            let ib = if ib.is_empty() { list.0.as_str() } else { ib };
            let own = get_name(&self.conn, ib, ip.as_str()).await;
            names.push(if own.trim().is_empty() {
                self.descendant_names(ib, ip.as_str(), 200)
                    .await
                    .unwrap_or_default()
            } else {
                own
            });
        }
        let exact = names.iter().position(|n| n.trim().to_lowercase() == want);
        let pick = exact.or_else(|| {
            let mut hits = names
                .iter()
                .enumerate()
                .filter(|(_, n)| n.to_lowercase().contains(&want));
            match (hits.next(), hits.next()) {
                (Some((i, _)), None) => Some(i),
                _ => None,
            }
        });
        let Some(i) = pick else {
            close().await;
            return Some(Err(format!(
                "no single option matches `{text}` (options: {})",
                names
                    .iter()
                    .map(|n| n.trim())
                    .filter(|n| !n.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        };
        let chosen = names[i].trim().to_string();
        let selected = select(i32::try_from(i).unwrap_or(i32::MAX)).await == Some(true);
        let committed = match commit_action {
            Some(a) if selected => self.do_action_index(&commit.0, &commit.1, a).await,
            _ => false,
        };
        if committed {
            // The toggle's label (several levels down) shows the committed choice.
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let mut shown = Vec::new();
                for (lb, lp, _) in self
                    .find_roles_below(&toggle.0, &toggle.1, &["label"], 8, 40)
                    .await
                {
                    shown.push(get_name(&self.conn, &lb, &lp).await.trim().to_lowercase());
                }
                if shown.contains(&chosen.to_lowercase()) {
                    return Some(Ok(chosen));
                }
            }
        }
        // Leave the dropdown closed whatever happened.
        if !self
            .find_roles_below(bus, combo, &["list"], 12, 400)
            .await
            .is_empty()
        {
            close().await;
        }
        Some(Err(format!("selecting option `{chosen}` did not take")))
    }

    /// Smart AT-SPI press: choose action by `explicit_action` (or [`PREFERRED_PRESS_ACTIONS`]),
    /// falling back to `Selection.SelectChild` on the parent when no action matches and
    /// `allow_selection` is true.
    pub async fn do_named_or_press_action(
        &self,
        bus: &str,
        path: &str,
        explicit_action: Option<&str>,
        allow_selection: bool,
        allow_menu: bool,
        prefer_parent_first: bool,
    ) -> std::result::Result<Option<PressViaAtspi>, String> {
        if explicit_action.is_none() && self.select_combo_option(bus, path).await == Some(true) {
            return Ok(Some(PressViaAtspi::Selection));
        }
        let mut actions = self.list_actions(bus, path).await;
        if actions.is_empty() {
            // Firefox reports no actions for an element outside the visible area until it has
            // been asked once; the second query answers.
            tokio::time::sleep(Duration::from_millis(120)).await;
            actions = self.list_actions(bus, path).await;
        }
        // "Show Menu" only for pointer presses: XWayland apps open the popup on the visible
        // workspace, which a background (`pointer:false`) press must not do. With an explicit
        // action the role only shapes the error hint (dropdowns).
        let role = if allow_menu || explicit_action.is_some() {
            get_role_name(&self.conn, bus, path).await
        } else {
            None
        };
        if let Some((idx, chosen_name)) =
            choose_press_action(&actions, explicit_action, role.as_deref())?
        {
            // `select` only selects: web tiles (Google Docs/Forms templates) that expose just
            // `select` open on a click handled by a child, which `select` never triggers.
            if explicit_action.is_none()
                && chosen_name.eq_ignore_ascii_case("select")
                && let Some(done) = self.click_covering_child(bus, path).await
            {
                return Ok(Some(PressViaAtspi::Action(done)));
            }
            if self.do_action_index(bus, path, idx).await {
                return Ok(Some(PressViaAtspi::Action(chosen_name)));
            }
            if explicit_action.is_some() {
                return Err(format!(
                    "AT-SPI action `{chosen_name}` (index {idx}) returned false"
                ));
            }
        }
        if explicit_action.is_none()
            && allow_selection
            && self.select_child_in_parent(bus, path).await
        {
            return Ok(Some(PressViaAtspi::Selection));
        }
        if explicit_action.is_none()
            && let Some(done) = self
                .press_overlapping_relative(bus, path, prefer_parent_first)
                .await
        {
            return Ok(Some(PressViaAtspi::Action(done)));
        }
        Ok(None)
    }

    /// Background "Enter" for Firefox's address bar: InsertText opens its suggestion list, whose
    /// first row (`example.com — Visit`, `foo — Search with Google`) is what Enter would open.
    /// Activates that row. Returns its name.
    pub async fn activate_url_suggestion(
        &self,
        bus: &str,
        path: &str,
        typed: &str,
    ) -> std::result::Result<String, String> {
        // The list is filled asynchronously and can still hold the previous query's rows: only
        // open a row that names what was typed (the address, or its host for a history row).
        let want = typed.trim().trim_end_matches('/').to_lowercase();
        let host = want
            .split_once("://")
            .map_or(want.as_str(), |(_, rest)| rest)
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        // "<address> — Visit" must name exactly the address; a history row "<title> — <url>"
        // must point at it or its host. A row that only contains it ("…pagefile:///page") is a
        // garbled entry, not what Enter would open.
        let norm = |u: &str| {
            let u = u.trim().trim_end_matches('/').to_lowercase();
            u.split_once("://")
                .map_or(u.clone(), |(_, rest)| rest.to_string())
                .trim_start_matches("www.")
                .to_string()
        };
        let want_n = norm(&want);
        let host_n = norm(&host);
        let names_typed = |n: &str| {
            let Some((head, tail)) = n.split_once(" \u{2014} ") else {
                return false;
            };
            let (head_n, tail_n) = (norm(head), norm(tail));
            if tail.trim_start().starts_with("Visit") || tail.trim_start().starts_with("Search") {
                return !want_n.is_empty() && head_n == want_n;
            }
            (!want_n.is_empty() && tail_n.starts_with(&want_n))
                || (host_n.len() > 3 && tail_n.starts_with(&host_n))
        };
        let is_suggestion = |n: &str| {
            n.split_once(" \u{2014} ")
                .is_some_and(|(_, tail)| tail.starts_with("Visit") || tail.starts_with("Search"))
        };
        // The list fills in asynchronously after the text lands (slower in a hidden window).
        for _ in 0..20 {
            let mut anc: ObjRef = (
                bus.to_string(),
                OwnedObjectPath::try_from(path).map_err(|e| e.to_string())?,
            );
            for _ in 0..3 {
                let Some((pbus, ppath)) = get_parent(&self.conn, &anc.0, anc.1.as_str()).await
                else {
                    break;
                };
                let pbus = if pbus.is_empty() { anc.0.clone() } else { pbus };
                anc = (pbus, ppath);
            }
            let mut queue: VecDeque<(ObjRef, usize)> = VecDeque::from([(anc, 0)]);
            let mut budget = 400usize;
            while let Some(((nbus, npath), depth)) = queue.pop_front() {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                let name = get_name(&self.conn, &nbus, npath.as_str()).await;
                // Enter opens the row Firefox marks selected (the autofilled or first result,
                // often a history row "Title — url"); a "— Visit"/"— Search" row otherwise.
                let selected_row = depth > 0
                    && !name.trim().is_empty()
                    && get_role_name(&self.conn, &nbus, npath.as_str())
                        .await
                        .as_deref()
                        == Some("list item")
                    && has_state(
                        &get_state(&self.conn, &nbus, npath.as_str()).await,
                        STATE_SELECTED,
                    );
                if depth > 0 && (selected_row || is_suggestion(name.trim())) && names_typed(&name) {
                    let actions = self.list_actions(&nbus, npath.as_str()).await;
                    if let Ok(Some((idx, _))) = choose_press_action(&actions, None, None)
                        && self.do_action_index(&nbus, npath.as_str(), idx).await
                    {
                        return Ok(name.trim().to_string());
                    }
                    // Firefox's result rows only offer `select` (highlight); their children offer
                    // `clickAncestor`, which clicks the row: that opens it, from a hidden
                    // workspace too.
                    if self.click_row_via_child(&nbus, npath.as_str()).await {
                        return Ok(name.trim().to_string());
                    }
                }
                if depth < 8 {
                    for c in get_children(&self.conn, &nbus, npath.as_str())
                        .await
                        .unwrap_or_default()
                    {
                        let cbus = if c.0.is_empty() { nbus.clone() } else { c.0 };
                        queue.push_back(((cbus, c.1), depth + 1));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        Err("the address bar showed no suggestion to open".to_string())
    }

    /// Run `clickAncestor` (or click/press/jump/activate) on the first child of `(bus, path)`
    /// that has one, up to two levels down. True when an action ran.
    async fn click_row_via_child(&self, bus: &str, path: &str) -> bool {
        let wanted = ["clickancestor", "click", "press", "jump", "activate"];
        let mut level: Vec<ObjRef> = match OwnedObjectPath::try_from(path) {
            Ok(p) => vec![(bus.to_string(), p)],
            Err(_) => return false,
        };
        for _ in 0..2 {
            let mut next = Vec::new();
            for (pbus, ppath) in &level {
                for (cbus, cpath) in get_children(&self.conn, pbus, ppath.as_str())
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .take(12)
                {
                    let cbus = if cbus.is_empty() { pbus.clone() } else { cbus };
                    let actions = self.list_actions(&cbus, cpath.as_str()).await;
                    if let Some(idx) = actions
                        .iter()
                        .position(|a| wanted.contains(&a.to_lowercase().as_str()))
                        && let Ok(idx) = i32::try_from(idx)
                        && self.do_action_index(&cbus, cpath.as_str(), idx).await
                    {
                        return true;
                    }
                    next.push((cbus, cpath));
                }
            }
            level = next;
        }
        false
    }

    /// Background "press Enter" for a text field: run the primary action of the nearest submit
    /// button (named exactly Search, Submit, Go, Send, OK or Find) found under the field's closest
    /// ancestors. Returns the button's name; `Err` explains why nothing was pressed.
    pub async fn press_submit_near(
        &self,
        bus: &str,
        path: &str,
    ) -> std::result::Result<String, String> {
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(path.to_string());
        let mut anc: ObjRef = (
            bus.to_string(),
            OwnedObjectPath::try_from(path).map_err(|e| e.to_string())?,
        );
        for _ in 0..4 {
            let Some((pbus, ppath)) = get_parent(&self.conn, &anc.0, anc.1.as_str()).await else {
                break;
            };
            let pbus = if pbus.is_empty() { anc.0.clone() } else { pbus };
            // Breadth-first under this ancestor, bounded.
            let mut queue: VecDeque<(ObjRef, usize)> =
                VecDeque::from([((pbus.clone(), ppath.clone()), 0)]);
            let mut budget = 300usize;
            while let Some(((nbus, npath), depth)) = queue.pop_front() {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                if !seen.insert(npath.to_string()) && depth > 0 {
                    continue;
                }
                if depth > 0 {
                    let role = get_role_name(&self.conn, &nbus, npath.as_str()).await;
                    if role
                        .as_deref()
                        .is_some_and(|r| matches!(r, "push button" | "button"))
                        && is_submit_name(&get_name(&self.conn, &nbus, npath.as_str()).await)
                    {
                        let name = get_name(&self.conn, &nbus, npath.as_str()).await;
                        let actions = self.list_actions(&nbus, npath.as_str()).await;
                        if let Ok(Some((idx, _))) = choose_press_action(&actions, None, None)
                            && self.do_action_index(&nbus, npath.as_str(), idx).await
                        {
                            return Ok(name.trim().to_string());
                        }
                        if self
                            .press_overlapping_relative(&nbus, npath.as_str(), false)
                            .await
                            .is_some()
                        {
                            return Ok(name.trim().to_string());
                        }
                    }
                }
                if depth < 5 {
                    for c in get_children(&self.conn, &nbus, npath.as_str())
                        .await
                        .unwrap_or_default()
                    {
                        let cbus = if c.0.is_empty() { nbus.clone() } else { c.0 };
                        queue.push_back(((cbus, c.1), depth + 1));
                    }
                }
            }
            anc = (pbus, ppath);
        }
        Err("found no Search/Submit/Go/Send/OK/Find button near the field".to_string())
    }

    /// Web pages often put the click handler on an element nested in (or wrapping) the one the
    /// tree names, e.g. YouTube's guide links (`<a>` around a `tp-yt-paper-item`). When the
    /// element itself has no usable action, run the primary action of a child (first few) or
    /// the parent that covers the element's centre. Returns e.g. `click (on child)`.
    async fn press_overlapping_relative(
        &self,
        bus: &str,
        path: &str,
        prefer_parent_first: bool,
    ) -> Option<String> {
        let me = get_extents(&self.conn, bus, path, 0).await?;
        let (cx, cy) = (
            i64::from(me.x) + i64::from(me.width) / 2,
            i64::from(me.y) + i64::from(me.height) / 2,
        );
        let mut relatives: Vec<(ObjRef, &str)> = Vec::new();
        if prefer_parent_first && let Some(parent) = get_parent(&self.conn, bus, path).await {
            relatives.push((parent, "parent"));
        }
        relatives.extend(
            get_children(&self.conn, bus, path)
                .await
                .unwrap_or_default()
                .into_iter()
                .take(4)
                .map(|c| (c, "child")),
        );
        if !prefer_parent_first && let Some(parent) = get_parent(&self.conn, bus, path).await {
            relatives.push((parent, "parent"));
        }
        for ((rbus, rpath), kind) in relatives {
            let rbus = if rbus.is_empty() {
                bus.to_string()
            } else {
                rbus
            };
            let Some(r) = get_extents(&self.conn, &rbus, rpath.as_str(), 0).await else {
                continue;
            };
            let covers = i64::from(r.x) <= cx
                && cx < i64::from(r.x) + i64::from(r.width)
                && i64::from(r.y) <= cy
                && cy < i64::from(r.y) + i64::from(r.height);
            if !covers {
                continue;
            }
            let actions = self.list_actions(&rbus, rpath.as_str()).await;
            if let Ok(Some((idx, name))) = choose_press_action(&actions, None, None)
                && self.do_action_index(&rbus, rpath.as_str(), idx).await
            {
                return Some(format!("{name} (on {kind})"));
            }
        }
        None
    }

    /// Run a real click (`click`, `press`, `jump` or `activate`) on one of the first few children
    /// covering the element's centre. Only children: a parent is usually a container whose
    /// click would "succeed" without picking this element.
    async fn click_covering_child(&self, bus: &str, path: &str) -> Option<String> {
        let me = get_extents(&self.conn, bus, path, 0).await?;
        let (cx, cy) = (
            i64::from(me.x) + i64::from(me.width) / 2,
            i64::from(me.y) + i64::from(me.height) / 2,
        );
        for (cbus, cpath) in get_children(&self.conn, bus, path)
            .await
            .unwrap_or_default()
            .into_iter()
            .take(4)
        {
            let cbus = if cbus.is_empty() {
                bus.to_string()
            } else {
                cbus
            };
            let Some(r) = get_extents(&self.conn, &cbus, cpath.as_str(), 0).await else {
                continue;
            };
            let covers = i64::from(r.x) <= cx
                && cx < i64::from(r.x) + i64::from(r.width)
                && i64::from(r.y) <= cy
                && cy < i64::from(r.y) + i64::from(r.height);
            if !covers {
                continue;
            }
            let actions = self.list_actions(&cbus, cpath.as_str()).await;
            if let Some((idx, name)) = actions.iter().enumerate().find(|(_, a)| {
                ["click", "press", "jump", "activate"]
                    .iter()
                    .any(|s| a.trim().eq_ignore_ascii_case(s))
            }) && self
                .do_action_index(&cbus, cpath.as_str(), idx as i32)
                .await
            {
                return Some(format!("{} (on child)", name.trim()));
            }
        }
        None
    }

    /// `Component.ScrollTo(ANYWHERE)`: ask the app to scroll the element into view (no pointer).
    pub async fn scroll_into_view(&self, bus: &str, path: &str) -> bool {
        let call = self.conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Component"),
            "ScrollTo",
            &(6u32,),
        );
        match tokio::time::timeout(Duration::from_secs(2), call).await {
            Ok(Ok(reply)) => reply.body().deserialize::<bool>().unwrap_or(false),
            _ => false,
        }
    }

    /// Interface names (`org.a11y.atspi.*`) implemented by `(bus, path)`; empty on error.
    pub async fn interfaces(&self, bus: &str, path: &str) -> Vec<String> {
        let call = self.conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetInterfaces",
            &(),
        );
        match tokio::time::timeout(Duration::from_secs(2), call).await {
            Ok(Ok(reply)) => reply
                .body()
                .deserialize::<Vec<String>>()
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// `org.a11y.atspi.Component.GrabFocus` (background focus, no pointer). `Err` carries the
    /// reason without the `pointer:false refused:` prefix.
    pub async fn grab_focus(&self, bus: &str, path: &str) -> std::result::Result<(), String> {
        let ifaces = self.interfaces(bus, path).await;
        if !ifaces.iter().any(|i| i.ends_with("Component")) {
            return Err("element does not implement AT-SPI Component (GrabFocus)".to_string());
        }
        let call = self.conn.call_method(
            Some(bus),
            path,
            Some("org.a11y.atspi.Component"),
            "GrabFocus",
            &(),
        );
        match tokio::time::timeout(Duration::from_secs(2), call).await {
            Ok(Ok(reply)) if reply.body().deserialize::<bool>().unwrap_or(false) => Ok(()),
            Ok(Ok(_)) => Err("AT-SPI GrabFocus returned false".to_string()),
            Ok(Err(e)) => Err(format!("AT-SPI GrabFocus failed: {e}")),
            Err(_) => Err("AT-SPI GrabFocus timed out (2s)".to_string()),
        }
    }

    /// Write `text` through `org.a11y.atspi.EditableText`: `SetTextContents` when `replace`, else
    /// `InsertText` at the caret. `Err` carries the reason without the refusal prefix.
    pub async fn write_editable_text(
        &self,
        bus: &str,
        path: &str,
        text: &str,
        replace: bool,
    ) -> std::result::Result<(), String> {
        let ifaces = self.interfaces(bus, path).await;
        if !ifaces.iter().any(|i| i.ends_with("EditableText")) {
            return Err("element does not implement AT-SPI EditableText".to_string());
        }
        let end = self.wait_for_last_write(bus, path).await?;
        let before = get_char_count(&self.conn, bus, path).await;
        let pos = match end {
            _ if replace => 0,
            Some(end) => end,
            None => self.caret_offset(bus, path).await,
        };
        let fut = async {
            if replace {
                let reply = self
                    .conn
                    .call_method(
                        Some(bus),
                        path,
                        Some("org.a11y.atspi.EditableText"),
                        "SetTextContents",
                        &(text,),
                    )
                    .await
                    .map_err(|e| format!("AT-SPI SetTextContents failed: {e}"))?;
                return if reply.body().deserialize::<bool>().unwrap_or(false) {
                    // GTK3 resets the caret to 0 after SetTextContents; put it at the end so a
                    // following InsertText appends. Best effort: offsets count characters.
                    let end = i32::try_from(text.chars().count()).unwrap_or(i32::MAX);
                    let _ = self
                        .conn
                        .call_method(
                            Some(bus),
                            path,
                            Some("org.a11y.atspi.Text"),
                            "SetCaretOffset",
                            &(end,),
                        )
                        .await;
                    Ok(())
                } else {
                    Err("AT-SPI SetTextContents returned false".to_string())
                };
            }
            let toolkit = if text.is_ascii() {
                None
            } else {
                self.app_toolkit_name(bus).await
            };
            let len = insert_text_len(text, toolkit.as_deref())?;
            let reply = self
                .conn
                .call_method(
                    Some(bus),
                    path,
                    Some("org.a11y.atspi.EditableText"),
                    "InsertText",
                    &(pos, text, len),
                )
                .await
                .map_err(|e| format!("AT-SPI InsertText failed: {e}"))?;
            if reply.body().deserialize::<bool>().unwrap_or(false) {
                Ok(())
            } else {
                Err("AT-SPI InsertText returned false".to_string())
            }
        };
        let written = tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .unwrap_or_else(|_| Err("AT-SPI EditableText write timed out (2s)".to_string()));
        let added = i32::try_from(text.chars().count()).unwrap_or(i32::MAX);
        if let Some(before) = before.filter(|_| written.is_ok()) {
            let after = added.saturating_add(if replace { 0 } else { before });
            let write = LastWrite {
                at: Instant::now(),
                before,
                after,
                at_end: replace || pos == before,
            };
            self.last_writes()
                .insert((bus.to_string(), path.to_string()), write);
        }
        written
    }

    fn last_writes(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), LastWrite>> {
        self.last_writes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until the app has noticed the last write to this field, and refuse if it does not.
    /// Returns where that write left the caret, for a hidden field: the caret the app reports was
    /// placed by the old text too.
    async fn wait_for_last_write(
        &self,
        bus: &str,
        path: &str,
    ) -> std::result::Result<Option<i32>, String> {
        let last = {
            let mut all = self.last_writes();
            all.retain(|_, w| w.at.elapsed() < WRITE_MEMORY);
            all.get(&(bus.to_string(), path.to_string())).copied()
        };
        let Some(last) = last else {
            return Ok(None);
        };
        // Only a hidden page lags, and there the user can't have emptied the field.
        if has_state(&get_state(&self.conn, bus, path).await, STATE_SHOWING) {
            return Ok(None);
        }
        let until = Instant::now() + WRITE_CATCH_UP;
        loop {
            let now = get_char_count(&self.conn, bus, path).await;
            if !now.is_some_and(|n| last.unnoticed(n)) {
                return Ok(now.filter(|_| last.at_end));
            }
            if Instant::now() >= until {
                return Err("the app still reports this field's text from before the last write (a hidden Firefox updates late), so writing again now would mix the two. Wait half a minute and retry, or write a field's whole text in one call".to_string());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Query `org.a11y.atspi.Application.ToolkitName` for `bus` (e.g. `"Qt"`, `"GTK"`, `"gtk"`).
    async fn app_toolkit_name(&self, bus: &str) -> Option<String> {
        let reply = self
            .conn
            .call_method(
                Some(bus),
                "/org/a11y/atspi/accessible/root",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.a11y.atspi.Application", "ToolkitName"),
            )
            .await
            .ok()?;
        let val = reply.body().deserialize::<OwnedValue>().ok()?;
        String::try_from(val).ok().filter(|s| !s.is_empty())
    }

    /// `Text.CaretOffset`, else `Text.CharacterCount` (append), else 0.
    async fn caret_offset(&self, bus: &str, path: &str) -> i32 {
        for prop in ["CaretOffset", "CharacterCount"] {
            if let Ok(reply) = self
                .conn
                .call_method(
                    Some(bus),
                    path,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.a11y.atspi.Text", prop),
                )
                .await
                && let Ok(v) = reply.body().deserialize::<OwnedValue>()
                && let Ok(n) = i32::try_from(v)
                && n >= 0
            {
                return n;
            }
        }
        0
    }

    /// Current accessible name of an object (empty on error).
    pub async fn object_name(&self, bus: &str, path: &str) -> String {
        get_name_timeout(&self.conn, bus, path, Duration::from_secs(2)).await
    }

    async fn select_target_apps(
        &self,
        root_children: &[ObjRef],
        window: Option<&WindowInfo>,
    ) -> (Vec<NodeRef>, Option<String>) {
        let Some(win) = window else {
            let all = root_children
                .iter()
                .map(|(b, p)| NodeRef {
                    bus_name: Arc::from(b.as_str()),
                    path: p.clone(),
                    depth: 0,
                    parent_el: None,
                    modal: None,
                    lenient_showing: false,
                    in_document: false,
                    clip: None,
                    origin: None,
                    window_title: None,
                })
                .collect();
            return (all, None);
        };

        // 1. PID-first match: query ONLY `org.freedesktop.DBus.GetConnectionUnixProcessID`
        // (handled by the bus daemon — never blocks on frozen apps), and only query `Name` on
        // the matched application.
        if let Some(target_pid) = win.pid.and_then(|p| u32::try_from(p).ok()) {
            let mut set = JoinSet::new();
            for (slot, (bus, path)) in root_children.iter().enumerate() {
                let conn = self.conn.clone();
                let bus = bus.clone();
                let path = path.clone();
                set.spawn(async move {
                    let pid = get_bus_pid(&conn, &bus).await;
                    (slot, bus, path, pid)
                });
            }

            let mut pids = Vec::with_capacity(root_children.len());
            while let Some(res) = set.join_next().await {
                if let Ok(item) = res {
                    pids.push(item);
                }
            }
            pids.sort_by_key(|(slot, _, _, _)| *slot);

            pids.retain(|(_, _, _, pid)| *pid == Some(target_pid));
            // On GNOME, Qt loads its GTK platform theme, and GTK registers a second app without
            // any windows for the same process: take the one that has some.
            let mut chosen = 0;
            if pids.len() > 1 {
                for (i, (_, bus, path, _)) in pids.iter().enumerate() {
                    let children = tokio::time::timeout(
                        APP_NAME_TIMEOUT,
                        get_children(&self.conn, bus, path.as_str()),
                    )
                    .await;
                    if matches!(children, Ok(Ok(c)) if !c.is_empty()) {
                        chosen = i;
                        break;
                    }
                }
            }
            if let Some((_, bus, path, _)) = pids.into_iter().nth(chosen) {
                let name =
                    get_name_timeout(&self.conn, &bus, path.as_str(), APP_NAME_TIMEOUT).await;
                let label = if name.is_empty() { bus.clone() } else { name };
                return (
                    vec![NodeRef {
                        bus_name: Arc::from(bus),
                        path,
                        depth: 0,
                        parent_el: None,
                        modal: None,
                        lenient_showing: false,
                        in_document: false,
                        clip: None,
                        origin: Some(win.rect),
                        window_title: Some(Arc::from(win.title.as_str())),
                    }],
                    Some(label),
                );
            }
        }

        // 2. Fallback (no PID or PID mismatch, e.g. sandboxed/Flatpak): query app names with a
        // strict 250ms per-app timeout so a single frozen app cannot stall window selection.
        let mut set = JoinSet::new();
        for (slot, (bus, path)) in root_children.iter().enumerate() {
            let conn = self.conn.clone();
            let bus = bus.clone();
            let path = path.clone();
            set.spawn(async move {
                let name = get_name_timeout(&conn, &bus, path.as_str(), APP_NAME_TIMEOUT).await;
                (slot, bus, path, name)
            });
        }

        let mut apps = Vec::with_capacity(root_children.len());
        while let Some(res) = set.join_next().await {
            if let Ok(item) = res {
                apps.push(item);
            }
        }
        apps.sort_by_key(|(slot, _, _, _)| *slot);

        if let Some((_, bus, path, name)) = apps
            .into_iter()
            .find(|(_, _, _, name)| matches_app_name(name, &win.class, &win.title))
        {
            return (
                vec![NodeRef {
                    bus_name: Arc::from(bus),
                    path,
                    depth: 0,
                    parent_el: None,
                    modal: None,
                    lenient_showing: false,
                    in_document: false,
                    clip: None,
                    origin: Some(win.rect),
                    window_title: Some(Arc::from(win.title.as_str())),
                }],
                Some(name),
            );
        }

        (Vec::new(), None)
    }
}

/// Fallback substring match on application name against window `class` or `title`.
/// Requires `app_name.len() >= 3` (trimmed) so short names don't spuriously match unrelated titles.
fn matches_app_name(app_name: &str, class: &str, title: &str) -> bool {
    let n = app_name.trim().to_ascii_lowercase();
    if n.len() < 3 {
        return false;
    }
    let class_lower = class.trim().to_ascii_lowercase();
    let title_lower = title.trim().to_ascii_lowercase();
    let class_match = !class_lower.is_empty()
        && (class_lower.contains(&n) || (class_lower.len() >= 3 && n.contains(&class_lower)));
    let title_match = !title_lower.is_empty() && title_lower.contains(&n);
    class_match || title_match
}

fn intern_bus(raw: &str, default_bus: &Arc<str>, pool: &mut HashMap<String, Arc<str>>) -> Arc<str> {
    if raw.is_empty() || raw == default_bus.as_ref() {
        Arc::clone(default_bus)
    } else if let Some(existing) = pool.get(raw) {
        Arc::clone(existing)
    } else {
        let arc: Arc<str> = Arc::from(raw);
        pool.insert(raw.to_string(), Arc::clone(&arc));
        arc
    }
}

/// Select which depth-1 children of a matched `application` correspond to `win`.
///
/// - Defunct children are always dropped.
/// - Showing `dialog`/`alert`/`file chooser` siblings (and other non-frame popups) are preserved.
/// - Among `frame`/`window` children, iconified and non-showing frames are skipped (falling back
///   to visible frames if no frame reports `STATE_SHOWING`), and if multiple frames remain, the
///   single best match is chosen (preferring `STATE_ACTIVE` when `win.focused`, then title match).
fn select_depth1_windows(
    candidates: &[Depth1Candidate],
    win: &WindowInfo,
    lenient_showing: bool,
) -> Vec<bool> {
    let mut keep = vec![false; candidates.len()];
    let mut frames: Vec<usize> = Vec::new();

    for (i, c) in candidates.iter().enumerate() {
        if has_state(&c.states, STATE_DEFUNCT) {
            continue;
        }
        if matches!(c.role.as_ref(), "frame" | "window") {
            if !has_state(&c.states, STATE_ICONIFIED) {
                frames.push(i);
            }
        } else if is_modal_role(&c.role) {
            let showing = has_state(&c.states, STATE_SHOWING)
                || (lenient_showing && has_state(&c.states, STATE_VISIBLE));
            if !has_state(&c.states, STATE_ICONIFIED) && (c.states.is_empty() || showing) {
                keep[i] = true;
            }
        } else {
            let showing = if lenient_showing {
                has_state(&c.states, STATE_VISIBLE)
            } else {
                has_state(&c.states, STATE_SHOWING)
            };
            if !has_state(&c.states, STATE_ICONIFIED) && (c.states.is_empty() || showing) {
                keep[i] = true;
            }
        }
    }

    // The target window IS one of the kept dialogs (title == dialog name): the app's main frame
    // is another toplevel, so leave its menu bar and widgets out of this window's view.
    let win_name = win.title.trim().to_ascii_lowercase();
    if !win_name.is_empty()
        && candidates.iter().zip(&keep).any(|(c, k)| {
            *k && is_modal_role(&c.role) && c.name.trim().to_ascii_lowercase() == win_name
        })
    {
        return keep;
    }

    if frames.is_empty() {
        return keep;
    }

    // Prefer showing frames; if a toolkit omits STATE_SHOWING on frames, fall back to visible ones.
    let showing_frames: Vec<usize> = frames
        .iter()
        .copied()
        .filter(|&i| {
            let s = &candidates[i].states;
            if s.is_empty() {
                true
            } else if lenient_showing {
                has_state(s, STATE_VISIBLE)
            } else {
                has_state(s, STATE_SHOWING)
            }
        })
        .collect();

    let eligible = if !showing_frames.is_empty() {
        showing_frames
    } else {
        frames
            .into_iter()
            .filter(|&i| {
                let s = &candidates[i].states;
                s.is_empty() || has_state(s, STATE_VISIBLE)
            })
            .collect()
    };

    if eligible.is_empty() {
        return keep;
    }
    if eligible.len() == 1 {
        keep[eligible[0]] = true;
        return keep;
    }

    let win_title = win.title.trim().to_ascii_lowercase();
    let best = eligible.iter().copied().max_by_key(|&i| {
        let c = &candidates[i];
        let active = has_state(&c.states, STATE_ACTIVE);
        let name_lower = c.name.trim().to_ascii_lowercase();
        let title_score: u8 = if !win_title.is_empty() && !name_lower.is_empty() {
            if name_lower == win_title {
                2
            } else if name_lower.contains(&win_title) || win_title.contains(&name_lower) {
                1
            } else {
                0
            }
        } else {
            0
        };
        let focused_active = if win.focused { u8::from(active) } else { 0 };
        let unfocused_inactive = if !win.focused { u8::from(!active) } else { 0 };
        // Prefer STATE_ACTIVE when `win.focused`, then title match, then inactive when
        // targeting an unfocused window, and earlier index on exact tie.
        (
            focused_active,
            title_score,
            unfocused_inactive,
            usize::MAX - i,
        )
    });

    if let Some(idx) = best {
        keep[idx] = true;
    }
    keep
}

/// Probe `(role, states, name)` for depth-1 children of a multi-window application in live BFS
/// and return only the children selected by [`select_depth1_windows`].
async fn filter_live_depth1_children(
    conn: &zbus::Connection,
    children: Vec<ObjRef>,
    win: &WindowInfo,
    lenient_showing: bool,
    deadline: Instant,
) -> Vec<ObjRef> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return children;
    }
    let probe_timeout = NODE_CALL_TIMEOUT.min(remaining);
    let mut set = JoinSet::new();
    for (slot, (bus, path)) in children.iter().enumerate() {
        let conn = conn.clone();
        let bus = bus.clone();
        let path = path.clone();
        set.spawn(async move {
            let probed = tokio::time::timeout(probe_timeout, async {
                let (role, states, name) = tokio::join!(
                    get_role_name(&conn, &bus, path.as_str()),
                    get_state(&conn, &bus, path.as_str()),
                    get_name(&conn, &bus, path.as_str()),
                );
                role.map(|r| Depth1Candidate {
                    role: r,
                    name,
                    states,
                })
            })
            .await
            .ok()
            .flatten();
            (slot, probed)
        });
    }

    let mut probed: Vec<Option<Depth1Candidate>> = (0..children.len()).map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        if let Ok((slot, item)) = joined {
            probed[slot] = item;
        }
    }

    // Only apply multi-window filtering if every probe succeeded cleanly; otherwise keep all
    // non-failed children so we never drop the real window on a transient timeout.
    if probed.iter().any(Option::is_none) {
        return children;
    }
    let candidates: Vec<Depth1Candidate> = probed.into_iter().flatten().collect();
    let keep = select_depth1_windows(&candidates, win, lenient_showing);
    children
        .into_iter()
        .zip(keep)
        .filter_map(|(child, k)| k.then_some(child))
        .collect()
}

/// Fetch and normalize `org.a11y.atspi.Cache.GetItems()` from `/org/a11y/atspi/cache`.
async fn fetch_app_cache(
    conn: &zbus::Connection,
    app_bus: &Arc<str>,
) -> Option<HashMap<NodeKey, CachedItem>> {
    let reply = conn
        .call_method(
            Some(app_bus.as_ref()),
            "/org/a11y/atspi/cache",
            Some("org.a11y.atspi.Cache"),
            "GetItems",
            &(),
        )
        .await
        .ok()?;
    let body = reply.body();
    if let Ok(items) = body.deserialize::<Vec<RawCacheItemChildren>>() {
        return Some(build_cache_from_children_items(items, app_bus));
    }
    if let Ok(items) = body.deserialize::<Vec<RawCacheItemIndexed>>() {
        return Some(build_cache_from_indexed_items(items, app_bus));
    }
    None
}

fn build_cache_from_children_items(
    items: Vec<RawCacheItemChildren>,
    app_bus: &Arc<str>,
) -> HashMap<NodeKey, CachedItem> {
    let mut pool: HashMap<String, Arc<str>> = HashMap::new();
    let mut map = HashMap::with_capacity(items.len());
    for (obj, _app, _parent, raw_children, interfaces, name, role, description, states) in items {
        let bus = intern_bus(&obj.0, app_bus, &mut pool);
        let children = raw_children
            .into_iter()
            .filter(|(_, p)| p.as_str() != ATSPI_NULL_PATH)
            .map(|(cbus, cpath)| (intern_bus(&cbus, app_bus, &mut pool), cpath))
            .collect();
        let key = (Arc::clone(&bus), obj.1.clone());
        map.insert(
            key,
            CachedItem {
                bus,
                path: obj.1,
                children,
                interfaces,
                name,
                role,
                description,
                states,
                declared_child_count: None,
            },
        );
    }
    map
}

/// One cached item's claim to be child `index` of a parent (indexed cache layout).
struct ParentLink {
    index: i32,
    order: usize,
    key: NodeKey,
    child_count: usize,
    named: bool,
}

/// GTK4 list views leave recycled (unbound) row widgets in the registry cache: they still name
/// the list as parent, carry index 0, no name and no children, so the cache lists far more
/// children than the parent's live `child_count` (nautilus: 53 vs 19). When a parent holds more
/// links than it declares, keep only one link per in-range index, preferring the bound item
/// (most children, then named). Parents that declare no children are left untouched.
fn drop_stale_links(links: Vec<ParentLink>, declared: usize) -> Vec<ParentLink> {
    if links.len() <= declared {
        return links;
    }
    let mut best: BTreeMap<i32, ParentLink> = BTreeMap::new();
    for link in links {
        if link.index < 0 || link.index as usize >= declared {
            continue;
        }
        let better = best
            .get(&link.index)
            .is_none_or(|cur| (link.child_count, link.named) > (cur.child_count, cur.named));
        if better {
            best.insert(link.index, link);
        }
    }
    best.into_values().collect()
}

fn build_cache_from_indexed_items(
    items: Vec<RawCacheItemIndexed>,
    app_bus: &Arc<str>,
) -> HashMap<NodeKey, CachedItem> {
    let mut pool: HashMap<String, Arc<str>> = HashMap::new();
    let mut map = HashMap::with_capacity(items.len());
    let mut parent_links: HashMap<NodeKey, Vec<ParentLink>> = HashMap::new();

    for (
        order,
        (
            obj,
            _app,
            parent,
            index_in_parent,
            child_count,
            interfaces,
            name,
            role,
            description,
            states,
        ),
    ) in items.into_iter().enumerate()
    {
        let bus = intern_bus(&obj.0, app_bus, &mut pool);
        let key = (Arc::clone(&bus), obj.1.clone());

        if parent.1.as_str() != ATSPI_NULL_PATH {
            let pbus = intern_bus(&parent.0, app_bus, &mut pool);
            let pkey = (pbus, parent.1);
            if pkey != key {
                parent_links.entry(pkey).or_default().push(ParentLink {
                    index: index_in_parent,
                    order,
                    key: key.clone(),
                    child_count: child_count.max(0) as usize,
                    named: !name.is_empty(),
                });
            }
        }

        map.insert(
            key,
            CachedItem {
                bus,
                path: obj.1,
                children: Vec::new(),
                interfaces,
                name,
                role,
                description,
                states,
                // -1: unknown (GTK3's atk-bridge for lists that manage their descendants, whose
                // rows it never caches): treat as "more than cached" so the walk goes live.
                declared_child_count: Some(if child_count < 0 {
                    usize::MAX
                } else {
                    child_count as usize
                }),
            },
        );
    }

    for (pkey, mut links) in parent_links {
        if let Some(parent_item) = map.get_mut(&pkey) {
            if let Some(declared) = parent_item
                .declared_child_count
                .filter(|d| *d > 0 && *d != usize::MAX)
            {
                links = drop_stale_links(links, declared);
            }
            links.sort_by_key(|l| (l.index, l.order));
            parent_item.children = links.into_iter().map(|l| l.key).collect();
        }
    }

    map
}

/// Walk the in-RAM `Cache.GetItems()` tree in deterministic BFS order, pruning defunct,
/// invisible, and inactive-window subtrees before issuing any per-node D-Bus calls.
///
/// Returns `None` if the cache is empty/incomplete or a surviving node references an uncached
/// subtree (so the caller falls back seamlessly to live BFS).
fn cache_walk_candidates(
    cache: &HashMap<NodeKey, CachedItem>,
    app_node: &NodeRef,
    window: Option<&WindowInfo>,
    tops: &[TopOrigin],
    max_depth: usize,
    max_nodes: usize,
) -> Option<(Vec<CacheCandidate>, Vec<String>, usize, usize)> {
    if cache.len() <= 1 {
        return None;
    }
    let root_key = (Arc::clone(&app_node.bus_name), app_node.path.clone());
    let root_item = cache.get(&root_key)?;
    if root_item.children.is_empty() && root_item.declared_child_count.is_some_and(|c| c > 0) {
        return None;
    }

    struct WalkEntry {
        key: NodeKey,
        depth: usize,
        parent_cand: Option<usize>,
        modal: Option<usize>,
        in_document: bool,
        clip_cand: Option<usize>,
        origin: Option<Rect>,
    }

    let mut queue: VecDeque<WalkEntry> = VecDeque::new();
    let mut visited: HashSet<NodeKey> = HashSet::with_capacity(cache.len().min(max_nodes));
    visited.insert(root_key.clone());
    queue.push_back(WalkEntry {
        key: root_key,
        depth: 0,
        parent_cand: None,
        modal: None,
        in_document: false,
        clip_cand: None,
        origin: app_node.origin,
    });

    let mut candidates: Vec<CacheCandidate> = Vec::new();
    let mut modals: Vec<String> = Vec::new();
    let mut doc_nodes = 0usize;
    let mut visited_nodes = 0usize;
    let lenient_showing = app_node.lenient_showing;

    while let Some(entry) = queue.pop_front() {
        if visited_nodes >= max_nodes {
            break;
        }
        visited_nodes += 1;

        let item = cache.get(&entry.key)?;
        let entry_origin = if entry.depth == 1 {
            origin_for(&item.name, tops, entry.origin)
        } else {
            entry.origin
        };
        let mut role = role_name_from_id(item.role);
        if role == "text" && has_state(&item.states, STATE_EDITABLE) {
            role = Cow::Borrowed("entry");
        }
        if has_state(&item.states, STATE_DEFUNCT) {
            continue;
        }
        if should_prune(&role, &item.states, entry.depth, lenient_showing) {
            let title = app_node
                .window_title
                .as_deref()
                .or(window.map(|w| w.title.as_str()));
            let keep = title.is_some()
                && gecko_unshown_tab(&role, &item.states, lenient_showing)
                && (!is_document_role(&role) || is_active_tab_document(&item.name, title));
            if !keep {
                continue;
            }
        }

        // If a surviving node reports more children than are present in the cache, fall back to
        // live BFS so lazy/cross-process subtrees (e.g. Firefox web documents) are never missed.
        if entry.depth < max_depth
            && item
                .declared_child_count
                .is_some_and(|declared| declared > item.children.len())
        {
            return None;
        }

        let my_modal = if opens_modal_scope(&role, &item.states, entry.in_document, lenient_showing)
        {
            modals.push(truncate_clean(&item.name, MAX_NAME_CHARS));
            Some(modals.len() - 1)
        } else {
            entry.modal
        };

        let mut child_parent_cand = entry.parent_cand;
        let mut child_clip_cand = entry.clip_cand;
        if wants_clip(&role, entry.in_document, lenient_showing)
            && has_interface(&item.interfaces, "Component")
        {
            child_clip_cand = Some(candidates.len());
            candidates.push(CacheCandidate {
                bus: Arc::clone(&item.bus),
                path: item.path.clone(),
                role: role.clone(),
                name: String::new(),
                states: item.states.clone(),
                depth: entry.depth,
                parent_cand: entry.parent_cand,
                modal: my_modal,
                needs_text_name: false,
                fetch_value: ValueFetchKind::None,
                lenient_showing,
                clip_cand: entry.clip_cand,
                clip_only: true,
                origin: entry_origin,
                in_document: entry.in_document,
            });
        }
        if entry.in_document && is_potentially_actionable_role(&role) {
            doc_nodes += 1;
        }
        if is_potentially_actionable_role(&role) && has_interface(&item.interfaces, "Component") {
            let name = if item.name.trim().is_empty()
                && uses_description_fallback(&role)
                && !item.description.trim().is_empty()
            {
                item.description.clone()
            } else {
                item.name.clone()
            };
            // Leaf web `section`s (a `<div>` holding only text, e.g. "Your response has been
            // recorded.") carry their text only in the Text interface, as on the live path.
            let leaf_web_section = role == "section"
                && entry.in_document
                && item.children.is_empty()
                && item.declared_child_count.unwrap_or(0) == 0;
            let needs_text_name = name.trim().is_empty()
                && (reads_text_as_name(&role) || leaf_web_section)
                && has_interface(&item.interfaces, "Text");
            let fetch_value = value_fetch_kind(&role, &item.interfaces);

            child_parent_cand = Some(candidates.len());
            candidates.push(CacheCandidate {
                bus: Arc::clone(&item.bus),
                path: item.path.clone(),
                role: role.clone(),
                name,
                states: item.states.clone(),
                depth: entry.depth,
                parent_cand: entry.parent_cand,
                modal: my_modal,
                needs_text_name,
                fetch_value,
                lenient_showing,
                clip_cand: entry.clip_cand,
                clip_only: false,
                origin: entry_origin,
                in_document: entry.in_document,
            });
        }

        if entry.depth >= max_depth || item.children.is_empty() {
            continue;
        }

        let child_in_document = entry.in_document || is_document_role(&role);
        if entry.depth == 0
            && role == "application"
            && item.children.len() > 1
            && let Some(win) = window
        {
            let mut d1_candidates = Vec::with_capacity(item.children.len());
            for child_key in &item.children {
                let child_item = cache.get(child_key)?;
                d1_candidates.push(Depth1Candidate {
                    role: role_name_from_id(child_item.role),
                    name: child_item.name.clone(),
                    states: child_item.states.clone(),
                });
            }
            let keep = select_depth1_windows(&d1_candidates, win, lenient_showing);
            for (child_key, kept) in item.children.iter().zip(keep) {
                if kept && visited.insert(child_key.clone()) {
                    queue.push_back(WalkEntry {
                        key: child_key.clone(),
                        depth: 1,
                        parent_cand: child_parent_cand,
                        modal: my_modal,
                        in_document: child_in_document,
                        clip_cand: child_clip_cand,
                        origin: entry_origin,
                    });
                }
            }
        } else {
            for child_key in &item.children {
                if visited.insert(child_key.clone()) {
                    queue.push_back(WalkEntry {
                        key: child_key.clone(),
                        depth: entry.depth + 1,
                        parent_cand: child_parent_cand,
                        modal: my_modal,
                        in_document: child_in_document,
                        clip_cand: child_clip_cand,
                        origin: entry_origin,
                    });
                }
            }
        }
    }

    Some((candidates, modals, visited_nodes, doc_nodes))
}

/// True if `interfaces` is empty (cache omitted interface list) or contains `org.a11y.atspi.<suffix>`.
fn has_interface(interfaces: &[String], short_name: &str) -> bool {
    if interfaces.is_empty() {
        return true;
    }
    interfaces.iter().any(|iface| {
        iface == short_name || iface.strip_prefix("org.a11y.atspi.") == Some(short_name)
    })
}

fn value_fetch_kind(role: &str, interfaces: &[String]) -> ValueFetchKind {
    match role {
        "entry" | "combo box" | "autocomplete" if has_interface(interfaces, "Text") => {
            ValueFetchKind::TextPrefix
        }
        "slider" | "progress bar" | "level bar" if has_interface(interfaces, "Value") => {
            ValueFetchKind::SliderReadout
        }
        "spin button" if has_interface(interfaces, "Value") => ValueFetchKind::SpinNumber,
        _ => ValueFetchKind::None,
    }
}

async fn fetch_cache_candidate_dynamic(
    conn: zbus::Connection,
    task: CacheFetchTask,
) -> CacheDynamicData {
    let bus_str = task.bus.as_ref();
    let path_str = task.path.as_str();
    let (extents, text_name, value) = tokio::join!(
        get_extents(&conn, bus_str, path_str, task.coord_type),
        async {
            if task.needs_text_name {
                get_text_all(&conn, bus_str, path_str, task.lenient_showing).await
            } else {
                None
            }
        },
        async {
            match task.fetch_value {
                ValueFetchKind::None => None,
                ValueFetchKind::TextPrefix => get_text_prefix(
                    &conn,
                    bus_str,
                    path_str,
                    (MAX_SEARCH_VALUE_CHARS + 1) as i32,
                    task.lenient_showing,
                )
                .await
                .map(|t| truncate_clean(&t, MAX_SEARCH_VALUE_CHARS))
                .filter(|t| !t.is_empty()),
                ValueFetchKind::SliderReadout => get_slider_readout(&conn, bus_str, path_str).await,
                ValueFetchKind::SpinNumber => {
                    get_value(&conn, bus_str, path_str).await.map(format_number)
                }
            }
        }
    );
    CacheDynamicData {
        extents,
        text_name,
        value,
    }
}

/// A menu item of a combo box's popup list (item -> menu -> combo box). GTK3 reports these
/// relative to the popup surface, whose position is unknown, and aligns the active item with the
/// combo, so items above it get negative coordinates. They are kept despite the bogus rects: they
/// are activated through AT-SPI2, never by pointer.
fn is_combo_popup_item(role: &str, parent_el: Option<usize>, elements: &[UiElement]) -> bool {
    if !matches!(role, "menu item" | "check menu item" | "radio menu item") {
        return false;
    }
    let Some(parent) = parent_el.and_then(|i| elements.get(i)) else {
        return false;
    };
    match parent.role.as_str() {
        "combo box" => true,
        "menu" => parent
            .parent
            .and_then(|i| elements.get(i))
            .is_some_and(|g| g.role == "combo box"),
        _ => false,
    }
}

fn resolve_parent_el(
    candidates: &[CacheCandidate],
    cand_to_el: &[Option<usize>],
    mut parent_cand: Option<usize>,
) -> Option<usize> {
    let mut hops = 0;
    while let Some(cidx) = parent_cand {
        if let Some(el_idx) = cand_to_el[cidx] {
            return Some(el_idx);
        }
        hops += 1;
        if hops > candidates.len() {
            break;
        }
        parent_cand = candidates[cidx].parent_cand;
    }
    None
}

/// True if an ancestor within [`element_map::NAME_DERIVE_HOPS`] is an unnamed container whose name
/// will be derived from this child during [`element_map::finalize`].
fn has_unnamed_deriving_ancestor(elements: &[UiElement], mut parent_el: Option<usize>) -> bool {
    let mut hops = 0;
    while let Some(idx) = parent_el {
        if hops >= element_map::NAME_DERIVE_HOPS {
            break;
        }
        let Some(el) = elements.get(idx) else {
            break;
        };
        if el.name.is_empty() && element_map::takes_derived_name(&el.role) {
            return true;
        }
        parent_el = el.parent;
        hops += 1;
    }
    false
}

/// Static text and table cells are capped at 75% of `max_elements` so they don't crowd out
/// controls, EXCEPT named children of unnamed `takes_derived_name` parents so `finalize()`
/// doesn't lose table row / list item names.
fn effective_element_cap(
    role: &str,
    name: &str,
    elements: &[UiElement],
    parent_el: Option<usize>,
    max_elements: usize,
) -> usize {
    let names_unnamed_ancestor = (element_map::is_text_role(role) || role == "table cell")
        && !name.trim().is_empty()
        && has_unnamed_deriving_ancestor(elements, parent_el);
    if element_map::is_soft_role(role) && !names_unnamed_ancestor {
        max_elements * 3 / 4
    } else {
        max_elements
    }
}

fn is_enabled_state(role: &str, states: &[u32]) -> bool {
    element_map::is_text_role(role)
        || states.is_empty()
        || has_state(states, STATE_ENABLED)
        || has_state(states, STATE_SENSITIVE)
}

fn is_checked_state(role: &str, states: &[u32]) -> bool {
    has_state(states, STATE_CHECKED)
        || (role == "toggle button" && has_state(states, STATE_PRESSED))
        || (matches!(
            role,
            "page tab" | "list item" | "tree item" | "table row" | "table cell"
        ) && has_state(states, STATE_SELECTED))
}

#[allow(clippy::too_many_arguments)]
fn build_ui_element(
    el_idx: usize,
    bus: &Arc<str>,
    path: &str,
    role: &str,
    name: &str,
    states: &[u32],
    rect: Rect,
    depth: usize,
    value: Option<String>,
    parent: Option<usize>,
    modal: Option<usize>,
) -> UiElement {
    UiElement {
        id: format!("e{}", el_idx + 1),
        bus: bus.as_ref().to_string(),
        path: path.to_string(),
        role: role.to_string(),
        name: truncate_clean(name, MAX_NAME_CHARS),
        full_name: (name.chars().count() > MAX_NAME_CHARS)
            .then(|| name.split_whitespace().collect::<Vec<_>>().join(" ")),
        rect,
        depth,
        focused: has_state(states, STATE_FOCUSED),
        enabled: is_enabled_state(role, states),
        checked: is_checked_state(role, states),
        expanded: if has_state(states, STATE_EXPANDED) {
            Some(true)
        } else if has_state(states, STATE_COLLAPSED) {
            Some(false)
        } else {
            None
        },
        full_value: value
            .clone()
            .filter(|v| v.chars().count() > MAX_VALUE_CHARS),
        value: value.map(|v| truncate_clean(&v, MAX_VALUE_CHARS)),
        parent,
        modal,
        offscreen: false,
    }
}

#[cfg(test)]
mod full_name_tests {
    use super::*;

    #[test]
    fn long_names_stay_matchable_beyond_the_display_cut() {
        let long = "Account created for Priya Raman. Confirmation code: K7Q-410";
        let el = build_ui_element(
            0,
            &Arc::from(":1.1"),
            "/p",
            "status bar",
            long,
            &[],
            Rect::new(0, 0, 10, 10),
            1,
            None,
            None,
            None,
        );
        assert!(el.name.chars().count() <= MAX_NAME_CHARS + 1);
        assert!(el.match_name().contains("Confirmation code: K7Q-410"));
        let map = ElementMap::from_elements(vec![el]);
        let q = element_map::NameQuery {
            name: "confirmation code".into(),
            role: None,
            exact: false,
        };
        assert_eq!(map.find(&q).len(), 1);
    }
}

/// GTK3 clears `STATE_SHOWING` on list rows scrolled out of their viewport (keeping
/// `STATE_VISIBLE`); they still answer actions, so target lookups keep them.
fn scrolled_out_of_view(node: &NodeRef, states: &[u32]) -> bool {
    node.clip.is_some()
        && !node.in_document
        && !node.lenient_showing
        && has_state(states, STATE_VISIBLE)
}

/// A named native element that passed the showing check but reports a 0x0 rect: GTK4 never
/// lays out a page shown while its window is on a hidden workspace (no frame clock), so a tab
/// switched to there has only 0x0 children. Listed, and marked `offscreen` (no position to
/// click; background actions and reads work).
fn not_laid_out(rect: Rect, lenient_showing: bool, name: &str) -> bool {
    !lenient_showing && rect.width == 0 && rect.height == 0 && !name.trim().is_empty()
}

/// GTK3 reports `i32::MIN` extents for rows scrolled out of view: no usable position.
fn usable_extents(r: Rect) -> Option<Rect> {
    (r.x > i32::MIN / 2 && r.y > i32::MIN / 2).then_some(r)
}

/// Two-stage node fetch: check `(Role, State)` first so defunct/invisible subtrees
/// are pruned *before* fetching expensive `Name`, `GetChildren`, or `GetExtents`.
async fn fetch_node_data(
    conn: zbus::Connection,
    node: NodeRef,
    want_children: bool,
    has_window_rect: bool,
    keep_scrolled: bool,
    scrolled_out: Arc<std::sync::atomic::AtomicUsize>,
) -> Option<NodeData> {
    let bus = node.bus_name.as_ref();
    let path = node.path.as_str();

    let (role, states) = tokio::join!(get_role_name(&conn, bus, path), get_state(&conn, bus, path));
    let mut role = role?;
    // GTK4 exposes editable text views as an unnamed `text`; treat them as inputs.
    if role == "text" && has_state(&states, STATE_EDITABLE) {
        role = Cow::Borrowed("entry");
    }

    if has_state(&states, STATE_DEFUNCT) {
        return None;
    }

    if should_prune(&role, &states, node.depth, node.lenient_showing) {
        let title = node.window_title.as_deref();
        let scrolled = scrolled_out_of_view(&node, &states);
        // GTK3 widgets added while the window is on a hidden workspace are never mapped
        // (not showing) nor allocated (GTK's default 1x1): new content, not a hidden page.
        let unallocated = !node.lenient_showing
            && !node.in_document
            && has_state(&states, STATE_VISIBLE)
            && get_extents(&conn, bus, path, 1)
                .await
                .is_some_and(|r| r.width == 1 && r.height == 1 && r.x <= i32::MIN / 2);
        if unallocated {
            // Listed: falls through as if showing (its rect is unusable, so it counts as not
            // laid out).
        } else if scrolled && !keep_scrolled {
            scrolled_out.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        if !scrolled
            && !unallocated
            && !(title.is_some() && gecko_unshown_tab(&role, &states, node.lenient_showing))
        {
            return None;
        }
        // Only the document whose name the window title carries is the active tab.
        if is_document_role(&role)
            && !is_active_tab_document(&get_name(&conn, bus, path).await, title)
        {
            return None;
        }
    }

    let maybe_actionable = is_potentially_actionable_role(&role);
    let coord_type: u32 = if has_window_rect { 1 } else { 0 }; // 1 = WINDOW, 0 = SCREEN
    let lenient_showing = node.lenient_showing;

    let wants_name = maybe_actionable || is_modal_role(&role);
    let (mut name, children, mut extents, value) = tokio::join!(
        async {
            if !wants_name {
                return String::new();
            }
            let name = get_name(&conn, bus, path).await;
            if name.trim().is_empty() {
                // Firefox `<pre>`/paragraphs and some labels carry their text only in the Text
                // interface; icon-only interactive controls often carry their label in Description.
                if reads_text_as_name(&role) {
                    return get_text_all(&conn, bus, path, lenient_showing)
                        .await
                        .unwrap_or_default();
                }
                if uses_description_fallback(&role) {
                    return get_description(&conn, bus, path).await;
                }
            }
            name
        },
        async {
            if want_children {
                get_children(&conn, bus, path).await.unwrap_or_default()
            } else {
                Vec::new()
            }
        },
        async {
            if maybe_actionable || wants_clip(&role, node.in_document, lenient_showing) {
                get_extents(&conn, bus, path, coord_type).await
            } else {
                None
            }
        },
        async {
            match role.as_ref() {
                // Firefox's URL bar is a `combo box` with a Text interface; GTK combos have none.
                "entry" | "combo box" | "autocomplete" => get_text_prefix(
                    &conn,
                    bus,
                    path,
                    (MAX_SEARCH_VALUE_CHARS + 1) as i32,
                    lenient_showing,
                )
                .await
                .map(|t| truncate_clean(&t, MAX_SEARCH_VALUE_CHARS))
                .filter(|t| !t.is_empty()),
                "slider" | "progress bar" | "level bar" => {
                    get_slider_readout(&conn, bus, path).await
                }
                "spin button" => get_value(&conn, bus, path).await.map(format_number),
                _ => None,
            }
        },
    );

    // Web text blocks such as `<pre>` (Firefox) are leaf `section`s whose text lives only in the
    // Text interface: list them as static text so page output is readable without screenshots.
    if role == "section" && node.in_document && want_children && children.is_empty() {
        let text = get_text_all(&conn, bus, path, lenient_showing)
            .await
            .map(|t| t.replace('\u{fffc}', ""))
            .filter(|t| !t.trim().is_empty());
        if let Some(text) = text {
            role = Cow::Borrowed("static");
            name = text;
            extents = get_extents(&conn, bus, path, coord_type).await;
        }
    }

    Some(NodeData {
        node,
        role,
        name,
        states,
        children,
        extents,
        value,
    })
}

async fn get_bus_pid(conn: &zbus::Connection, bus_name: &str) -> Option<u32> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
            &(bus_name,),
        )
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

async fn get_children(conn: &zbus::Connection, bus_name: &str, path: &str) -> Result<Vec<ObjRef>> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        )
        .await?;
    let children: Vec<ObjRef> = reply.body().deserialize()?;
    Ok(children)
}

/// Fetch the role via the numeric `GetRole` (AtspiRole enum) and map it to a canonical
/// libatspi-style name. Toolkits disagree on `GetRoleName` strings (GTK4 says `tab` and
/// `text box` where GTK3 says `page tab` and `text`), so the numeric ID is authoritative.
async fn get_role_name(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
) -> Option<Cow<'static, str>> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetRole",
            &(),
        )
        .await
        .ok()?;
    let id: u32 = reply.body().deserialize().ok()?;
    Some(role_name_from_id(id))
}

/// Map `AtspiRole` numeric IDs (atspi-constants.h) to the names used throughout this crate.
fn role_name_from_id(id: u32) -> Cow<'static, str> {
    let name = match id {
        1 => "accelerator label",
        2 => "alert",
        3 => "animation",
        4 => "arrow",
        5 => "calendar",
        6 => "canvas",
        7 => "check box",
        8 => "check menu item",
        9 => "color chooser",
        10 => "column header",
        11 => "combo box",
        12 => "date editor",
        13 => "desktop icon",
        14 => "desktop frame",
        15 => "dial",
        16 => "dialog",
        17 => "directory pane",
        18 => "drawing area",
        19 => "file chooser",
        20 => "filler",
        21 => "focus traversable",
        22 => "font chooser",
        23 => "frame",
        24 => "glass pane",
        25 => "html container",
        26 => "icon",
        27 => "image",
        28 => "internal frame",
        29 => "label",
        30 => "layered pane",
        31 => "list",
        32 => "list item",
        33 => "menu",
        34 => "menu bar",
        35 => "menu item",
        36 => "option pane",
        37 => "page tab",
        38 => "page tab list",
        39 => "panel",
        40 => "password text",
        41 => "popup menu",
        42 => "progress bar",
        43 => "push button",
        44 => "radio button",
        45 => "radio menu item",
        46 => "root pane",
        47 => "row header",
        48 => "scroll bar",
        49 => "scroll pane",
        50 => "separator",
        51 => "slider",
        52 => "spin button",
        53 => "split pane",
        54 => "status bar",
        55 => "table",
        56 => "table cell",
        57 => "table column header",
        58 => "table row header",
        59 => "tearoff menu item",
        60 => "terminal",
        61 => "text",
        62 => "toggle button",
        63 => "tool bar",
        64 => "tool tip",
        65 => "tree",
        66 => "tree table",
        67 => "unknown",
        68 => "viewport",
        69 => "window",
        70 => "extended",
        71 => "header",
        72 => "footer",
        73 => "paragraph",
        74 => "ruler",
        75 => "application",
        76 => "autocomplete",
        77 => "editbar",
        78 => "embedded component",
        79 => "entry",
        80 => "chart",
        81 => "caption",
        82 => "document frame",
        83 => "heading",
        84 => "page",
        85 => "section",
        86 => "redundant object",
        87 => "form",
        88 => "link",
        89 => "input method window",
        90 => "table row",
        91 => "tree item",
        92 => "document spreadsheet",
        93 => "document presentation",
        94 => "document text",
        95 => "document web",
        96 => "document email",
        97 => "comment",
        98 => "list box",
        99 => "grouping",
        100 => "image map",
        101 => "notification",
        102 => "info bar",
        103 => "level bar",
        104 => "title bar",
        105 => "block quote",
        106 => "audio",
        107 => "video",
        108 => "definition",
        109 => "article",
        110 => "landmark",
        111 => "log",
        112 => "marquee",
        113 => "math",
        114 => "rating",
        115 => "timer",
        116 => "static",
        117 => "math fraction",
        118 => "math root",
        119 => "subscript",
        120 => "superscript",
        121 => "description list",
        122 => "description term",
        123 => "description value",
        124 => "footnote",
        125 => "content deletion",
        126 => "content insertion",
        127 => "mark",
        128 => "suggestion",
        129 => "push button menu",
        130 => "switch",
        other => return Cow::Owned(format!("role#{other}")),
    };
    Cow::Borrowed(name)
}

async fn get_name(conn: &zbus::Connection, bus_name: &str, path: &str) -> String {
    let Ok(reply) = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Name"),
        )
        .await
    else {
        return String::new();
    };
    let Ok(val) = reply.body().deserialize::<OwnedValue>() else {
        return String::new();
    };
    String::try_from(val).unwrap_or_default()
}

async fn get_name_timeout(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    timeout: Duration,
) -> String {
    tokio::time::timeout(timeout, get_name(conn, bus_name, path))
        .await
        .unwrap_or_default()
}

async fn get_description(conn: &zbus::Connection, bus_name: &str, path: &str) -> String {
    let Ok(reply) = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Description"),
        )
        .await
    else {
        return String::new();
    };
    let Ok(val) = reply.body().deserialize::<OwnedValue>() else {
        return String::new();
    };
    String::try_from(val).unwrap_or_default()
}

/// `Accessible.Parent` as `(bus, path)`; `None` for roots or on error.
async fn get_parent(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<ObjRef> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Parent"),
        )
        .await
        .ok()?;
    let val = reply.body().deserialize::<OwnedValue>().ok()?;
    let parent = ObjRef::try_from(val).ok()?;
    (parent.1.as_str() != ATSPI_NULL_PATH && !parent.0.is_empty()).then_some(parent)
}

async fn get_index_in_parent(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<i32> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetIndexInParent",
            &(),
        )
        .await
        .ok()?;
    reply.body().deserialize::<i32>().ok()
}

async fn get_state(conn: &zbus::Connection, bus_name: &str, path: &str) -> Vec<u32> {
    let Ok(reply) = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetState",
            &(),
        )
        .await
    else {
        return Vec::new();
    };
    reply.body().deserialize().unwrap_or_default()
}

async fn get_extents(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    coord_type: u32,
) -> Option<Rect> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Component"),
            "GetExtents",
            &(coord_type,),
        )
        .await
        .ok()?;
    let (x, y, w, h): (i32, i32, i32, i32) = reply.body().deserialize().ok()?;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(Rect::new(x, y, w as u32, h as u32))
}

/// Address of a web document.
async fn document_url(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<String> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Document"),
            "GetAttributeValue",
            &("DocURL",),
        )
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

/// `org.a11y.atspi.Text.CharacterCount`, `None` if the interface is missing.
async fn get_char_count(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<i32> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Text", "CharacterCount"),
        )
        .await
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    i32::try_from(val).ok()
}

/// Clamp a requested prefix length to the real character count: Gecko answers `GetText(0, end)`
/// with an empty string when `end > CharacterCount`, so never ask for more than exists.
fn clamp_text_end(count: i32, limit: i32) -> i32 {
    limit.clamp(0, count.max(0))
}

/// First `limit` characters of the `Text` interface (`None` if the interface is missing), cleaned
/// of U+FFFC placeholders. When `clamp_to_count` is `false` (non-Gecko toolkits), skips the
/// `CharacterCount` pre-flight RTT and calls `GetText(0, limit)` directly.
async fn get_text_prefix(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    limit: i32,
    clamp_to_count: bool,
) -> Option<String> {
    if limit <= 0 {
        return Some(String::new());
    }
    let end = if clamp_to_count {
        let count = get_char_count(conn, bus_name, path).await?;
        clamp_text_end(count, limit)
    } else {
        limit
    };
    if end == 0 {
        return Some(String::new());
    }
    let text = call_get_text(conn, bus_name, path, end).await?;
    Some(strip_object_chars(&text))
}

/// Bounded `Text` readout (capped at [`MAX_TEXT_NAME_CHARS`] characters, clamped via
/// `CharacterCount` on Gecko) cleaned of object-replacement characters.
async fn get_text_all(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    lenient_showing: bool,
) -> Option<String> {
    get_text_prefix(conn, bus_name, path, MAX_TEXT_NAME_CHARS, lenient_showing).await
}

/// Drop U+FFFC (embedded-object placeholders that Gecko leaves in container text).
fn strip_object_chars(s: &str) -> String {
    if !s.contains('\u{fffc}') {
        return s.to_string();
    }
    s.chars().filter(|&c| c != '\u{fffc}').collect()
}

async fn call_get_text(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    end: i32,
) -> Option<String> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Text"),
            "GetText",
            &(0i32, end),
        )
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

/// `org.a11y.atspi.Value.CurrentValue`, `None` if the interface is missing.
async fn get_value(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<f64> {
    get_value_prop(conn, bus_name, path, "CurrentValue").await
}

/// Slider/progress readout as a percentage of its range (`75%`), fetched in a single
/// `org.freedesktop.DBus.Properties.GetAll("org.a11y.atspi.Value")` RTT. Falls back to the raw
/// value when the range is unknown or degenerate.
async fn get_slider_readout(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<String> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &("org.a11y.atspi.Value",),
        )
        .await
        .ok()?;
    let mut props: HashMap<String, OwnedValue> = reply.body().deserialize().ok()?;
    let cur = props
        .remove("CurrentValue")
        .and_then(|v| f64::try_from(v).ok())?;
    let min = props
        .remove("MinimumValue")
        .and_then(|v| f64::try_from(v).ok());
    let max = props
        .remove("MaximumValue")
        .and_then(|v| f64::try_from(v).ok());
    Some(format_slider_value(cur, min, max))
}

fn format_slider_value(cur: f64, min: Option<f64>, max: Option<f64>) -> String {
    match (min, max) {
        (Some(lo), Some(hi)) if cur.is_finite() && lo.is_finite() && hi.is_finite() && hi > lo => {
            format_percent(cur, lo, hi)
        }
        _ => format_number(cur),
    }
}

fn format_percent(cur: f64, lo: f64, hi: f64) -> String {
    let span = hi - lo;
    if !cur.is_finite() || !lo.is_finite() || !hi.is_finite() || !span.is_finite() || span <= 0.0 {
        return format_number(cur);
    }
    let pct = ((cur - lo) / span) * 100.0;
    if !pct.is_finite() {
        return format_number(cur);
    }
    format!("{}%", pct.round() as i64)
}

async fn get_value_prop(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    prop: &str,
) -> Option<f64> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Value", prop),
        )
        .await
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    f64::try_from(val).ok()
}

fn format_number(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v:.2}")
    }
}

fn has_state(states: &[u32], bit: usize) -> bool {
    let word = bit / 32;
    let offset = bit % 32;
    states
        .get(word)
        .is_some_and(|bits| (bits & (1u32 << offset)) != 0)
}

fn is_potentially_actionable_role(role: &str) -> bool {
    matches!(
        role,
        "push button"
            | "button"
            | "push button menu"
            | "toggle button"
            | "check box"
            | "radio button"
            | "menu item"
            | "check menu item"
            | "radio menu item"
            | "menu"
            | "link"
            | "entry"
            | "password text"
            | "combo box"
            | "autocomplete"
            | "page tab"
            | "list item"
            | "tree item"
            | "spin button"
            | "slider"
            | "progress bar"
            | "level bar"
            | "switch"
            | "column header"
            | "row header"
            | "text"
            | "heading"
            | "status bar"
            | "table row"
            | "table cell"
            | "label"
            | "static"
            | "paragraph"
            | "section"
            | "caption"
    )
}

/// Interactive controls whose `Accessible.Description` is used as a fallback label when their
/// accessible `Name` is empty (e.g. icon-only toolbar buttons).
fn uses_description_fallback(role: &str) -> bool {
    matches!(
        role,
        "push button"
            | "button"
            | "push button menu"
            | "toggle button"
            | "link"
            | "menu item"
            | "check menu item"
            | "radio menu item"
            | "menu"
    )
}

/// Named-only roles: static text is kept only when it has (or was given) a name.
fn is_actionable_role(role: &str, name: &str) -> bool {
    if element_map::is_text_role(role) {
        !name.trim().is_empty()
    } else {
        is_potentially_actionable_role(role)
    }
}

/// Text-bearing roles whose Text interface is read when the accessible name is empty
/// (sections are excluded: they are mostly layout wrappers whose text is their children's).
fn reads_text_as_name(role: &str) -> bool {
    matches!(
        role,
        "label" | "static" | "paragraph" | "caption" | "heading" | "text" | "status bar"
    )
}

/// Subtrees to skip before fetching anything else. Hidden/defunct nodes are pruned. Gecko only sets
/// `STATE_SHOWING` on tab content (the active tab's `internal frame`/`document web`; background tabs
/// are VISIBLE but not SHOWING), so `lenient_showing` requires VISIBLE alone except for those
/// content containers, which still need SHOWING so hidden tabs are skipped. For other toolkits,
/// document containers are never pruned for lacking SHOWING.
fn should_prune(role: &str, states: &[u32], depth: usize, lenient_showing: bool) -> bool {
    let is_container_root =
        depth <= 1 || matches!(role, "application" | "frame" | "dialog" | "window");
    if is_container_root || states.is_empty() {
        return false;
    }
    if !has_state(states, STATE_VISIBLE) {
        return true;
    }
    let is_content_container = matches!(
        role,
        "document web"
            | "document frame"
            | "document spreadsheet"
            | "document presentation"
            | "document text"
            | "document email"
            | "internal frame"
            | "embedded component"
    );
    let lenient = if lenient_showing {
        !is_content_container
    } else {
        is_content_container
    };
    !lenient && !has_state(states, STATE_SHOWING)
}

/// Gecko clears `STATE_SHOWING` on every tab's content, the active tab's included, while its
/// window is on a hidden workspace, so [`should_prune`] would drop the whole page. Such a VISIBLE
/// tab container is kept when its document is the active tab ([`is_active_tab_document`]).
fn gecko_unshown_tab(role: &str, states: &[u32], lenient_showing: bool) -> bool {
    lenient_showing
        && matches!(role, "internal frame" | "document web" | "document frame")
        && has_state(states, STATE_VISIBLE)
        && !has_state(states, STATE_SHOWING)
}

/// Whether a document named `name` is the active tab of a window titled `title`: browsers title
/// the window `<page title> — <browser>` (or `-` / `–`).
fn is_active_tab_document(name: &str, title: Option<&str>) -> bool {
    let (name, Some(title)) = (name.trim(), title) else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    match title.trim().strip_prefix(name) {
        Some("") => true,
        Some(rest) => [" — ", " - ", " – "]
            .iter()
            .any(|sep| rest.starts_with(sep)),
        None => false,
    }
}

/// Toolkits that don't maintain `STATE_SHOWING` (Firefox/Gecko).
fn toolkit_omits_showing(toolkit: &str) -> bool {
    let t = toolkit.to_ascii_lowercase();
    t.contains("gecko") || t.contains("mozilla")
}

/// `ToolkitName` of each start node's application (empty if unreadable), concurrently.
async fn futures_toolkits(conn: &zbus::Connection, nodes: &[NodeRef]) -> Vec<String> {
    let mut set = JoinSet::new();
    for (slot, node) in nodes.iter().enumerate() {
        let conn = conn.clone();
        let bus = Arc::clone(&node.bus_name);
        let path = node.path.clone();
        set.spawn(async move { (slot, get_toolkit_name(&conn, &bus, path.as_str()).await) });
    }
    let mut out = vec![String::new(); nodes.len()];
    while let Some(Ok((slot, name))) = set.join_next().await {
        out[slot] = name;
    }
    out
}

async fn get_toolkit_name(conn: &zbus::Connection, bus_name: &str, path: &str) -> String {
    let call = conn.call_method(
        Some(bus_name),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.a11y.atspi.Application", "ToolkitName"),
    );
    let Ok(Ok(reply)) = tokio::time::timeout(NODE_CALL_TIMEOUT, call).await else {
        return String::new();
    };
    let Ok(val) = reply.body().deserialize::<OwnedValue>() else {
        return String::new();
    };
    String::try_from(val).unwrap_or_default()
}

/// `(lowercased trimmed title, screen rect)` of one mapped window of the walked app.
type TopOrigin = (String, Rect);

/// Windows of `window`'s process (same pid), keyed by title, so each toplevel the walk meets can
/// be given its own origin. Empty when the pid is unknown or no other windows were supplied.
fn toplevel_origins(window: Option<&WindowInfo>, all: &[WindowInfo]) -> Vec<TopOrigin> {
    let Some(win) = window else {
        return Vec::new();
    };
    all.iter()
        .filter(|w| w.pid.is_some() && w.pid == win.pid)
        .filter_map(|w| {
            let t = w.title.trim().to_ascii_lowercase();
            (!t.is_empty()).then_some((t, w.rect))
        })
        .collect()
}

/// A toplevel's own screen extents are usable as an origin only when non-empty and not the
/// `0,0` some Wayland-native toolkits report for everything.
fn usable_screen_origin(r: Rect) -> Option<Rect> {
    (r.is_non_empty() && (r.x != 0 || r.y != 0)).then_some(r)
}

/// Origin of the depth-1 toplevel called `name`: its own window's rect when one matches by
/// title, else `default` (the picked window's rect).
fn origin_for(name: &str, tops: &[TopOrigin], default: Option<Rect>) -> Option<Rect> {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return default;
    }
    tops.iter()
        .find(|(t, _)| *t == n)
        .map(|(_, r)| *r)
        .or(default)
}

/// A window this young (since its first snapshot) may still be building its page.
const PAGE_YOUNG: Duration = Duration::from_secs(15);
/// How long a snapshot waits for a young Firefox window's empty page to fill.
const PAGE_WAIT: Duration = Duration::from_secs(3);

/// Origin that maps a popup's reported extents `raw` onto the compositor window `win` showing
/// it: `raw`'s corner lands on `win`'s corner, and the origin spans to `win`'s far edge so
/// [`is_on_screen`] accepts everything inside the popup window.
fn popup_anchor(raw: Rect, win: Rect) -> Rect {
    let x = win.x.saturating_sub(raw.x);
    let y = win.y.saturating_sub(raw.y);
    let width =
        (i64::from(win.x) + i64::from(win.width) - i64::from(x)).clamp(1, i64::from(u32::MAX));
    let height =
        (i64::from(win.y) + i64::from(win.height) - i64::from(y)).clamp(1, i64::from(u32::MAX));
    Rect::new(x, y, width as u32, height as u32)
}

/// The origin for a window at `win` whose frame reports `raw` inside it: `None` when the frame
/// starts at the corner as it should, or is something else than the whole window.
fn undo_inset(raw: Rect, win: Rect) -> Option<Rect> {
    const MAX_SHADOW: i32 = 64;
    let shifted = (0..=MAX_SHADOW).contains(&raw.x)
        && (0..=MAX_SHADOW).contains(&raw.y)
        && (raw.x, raw.y) != (0, 0);
    let whole = raw.width.abs_diff(win.width) <= 2 && raw.height.abs_diff(win.height) <= 2;
    (shifted && whole).then(|| popup_anchor(raw, win))
}

/// The content area of a Qt window that draws its own titlebar (GNOME has no server-side ones):
/// the compositor's rect includes the titlebar and thin borders, but Qt counts positions from the
/// content below them. `None` when the two agree.
fn qt_titlebar_inset(raw: Rect, win: Rect) -> Option<Rect> {
    const MAX_BORDERS: u32 = 32;
    const MAX_TITLEBAR: u32 = 64;
    if (raw.x, raw.y) != (0, 0) || !raw.is_non_empty() {
        return None;
    }
    let sides = win.width.checked_sub(raw.width)?;
    // The bottom border is as thick as the side ones; the rest of the height is the titlebar.
    let top = win.height.checked_sub(raw.height)?.checked_sub(sides / 2)?;
    (sides <= MAX_BORDERS && (1..=MAX_TITLEBAR).contains(&top)).then(|| {
        Rect::new(
            win.x.saturating_add((sides / 2) as i32),
            win.y.saturating_add(top as i32),
            raw.width,
            raw.height,
        )
    })
}

/// How to correct the window origin for apps of `toolkit`, if they need it.
fn frame_inset_fix(toolkit: &str) -> Option<fn(Rect, Rect) -> Option<Rect>> {
    if toolkit_omits_showing(toolkit) {
        Some(undo_inset)
    } else if toolkit.eq_ignore_ascii_case("qt") {
        Some(qt_titlebar_inset)
    } else {
        None
    }
}

/// Convert window-relative AT-SPI2 extents (`ATSPI_COORD_TYPE_WINDOW`) into logical
/// screen coordinates using `window_rect`, with saturating arithmetic.
fn normalize_rect(raw: Rect, window_rect: Option<Rect>) -> Rect {
    let Some(win) = window_rect else {
        return raw;
    };
    Rect::new(
        raw.x.saturating_add(win.x),
        raw.y.saturating_add(win.y),
        raw.width,
        raw.height,
    )
}

/// Scrollable containers whose rect bounds what the user can actually see of their children.
/// GTK4 keeps recycled/off-screen rows in the tree with extents above the viewport (under the
/// header bar), so those rows must be dropped rather than reported at a clickable-looking spot.
fn is_clip_role(role: &str) -> bool {
    matches!(
        role,
        "scroll pane" | "viewport" | "list" | "tree table" | "table" | "tree"
    )
}

/// Clip containers apply to native toolkits only: not inside web documents and not for Gecko,
/// where content may legitimately overflow its container's rect.
fn wants_clip(role: &str, in_document: bool, lenient_showing: bool) -> bool {
    is_clip_role(role) && !in_document && !lenient_showing
}

/// Narrow `parent` by a scroll container's own rect. A container without a usable rect keeps the
/// parent clip; one entirely outside it clips everything below it (zero-sized region).
fn narrow_clip(parent: Option<Rect>, own: Rect) -> Rect {
    if !own.is_non_empty() {
        return parent.unwrap_or(Rect::new(
            i32::MIN / 2,
            i32::MIN / 2,
            u32::MAX / 2,
            u32::MAX / 2,
        ));
    }
    match parent {
        None => own,
        Some(p) => own.intersect(p).unwrap_or(Rect::new(own.x, own.y, 0, 0)),
    }
}

/// True when enough of `rect` lies inside `clip` to be a sensible click target: at least 30% of
/// its area and 4 px of height. `None` means unclipped. The element keeps its real rect.
fn mostly_visible(rect: Rect, clip: Option<Rect>) -> bool {
    let Some(clip) = clip else {
        return true;
    };
    let Some(vis) = rect.intersect(clip) else {
        return false;
    };
    let area = u64::from(rect.width) * u64::from(rect.height);
    let vis_area = u64::from(vis.width) * u64::from(vis.height);
    vis.height >= 4.min(rect.height) && vis_area * 100 >= area * 30
}

fn is_on_screen(rect: Rect, window_rect: Option<Rect>) -> bool {
    if rect.width == 0 || rect.height == 0 {
        return false;
    }
    let Some(win) = window_rect else {
        // Multi-monitor layouts can place outputs at negative coordinates; accept plausible
        // screen-space rects while rejecting i32::MIN/MAX toolkit off-screen sentinels.
        return rect.x > -32_768 && rect.y > -32_768 && rect.x < 32_768 && rect.y < 32_768;
    };
    let rx1 = rect.x as i64;
    let ry1 = rect.y as i64;
    let rx2 = rx1 + rect.width as i64;
    let ry2 = ry1 + rect.height as i64;
    let wx1 = win.x as i64;
    let wy1 = win.y as i64;
    let wx2 = wx1 + win.width as i64;
    let wy2 = wy1 + win.height as i64;
    rx2 > wx1 && rx1 < wx2 && ry2 > wy1 && ry1 < wy2
}

/// Collapse runs of whitespace to single ASCII spaces and truncate to at most `max_chars`
/// characters (ending in `…` if truncated) in a single pass without intermediate allocations.
fn truncate_clean(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(s.len().min(max_chars.saturating_mul(4)));
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    for ch in s.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count >= max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }

    if truncated {
        out.pop();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_bits(bits: &[usize]) -> Vec<u32> {
        let mut words = vec![0u32; 2];
        for &b in bits {
            words[b / 32] |= 1u32 << (b % 32);
        }
        words
    }

    fn test_window(title: &str, focused: bool) -> WindowInfo {
        WindowInfo {
            id: "0x1".into(),
            class: "firefox".into(),
            title: title.into(),
            workspace: "1".into(),
            rect: Rect::new(0, 0, 1920, 1080),
            focused,
            pid: Some(1234),
        }
    }

    fn obj_path(s: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(s).unwrap()
    }

    #[test]
    fn shifts_window_relative_coords_accurately() {
        let win = Rect::new(22, 22, 1876, 638);
        assert_eq!(
            normalize_rect(Rect::new(10, 12, 120, 32), Some(win)),
            Rect::new(32, 34, 120, 32)
        );
        // Even elements at (100, 100) inside a (22, 22) tiled window shift cleanly to (122, 122).
        assert_eq!(
            normalize_rect(Rect::new(100, 100, 80, 24), Some(win)),
            Rect::new(122, 122, 80, 24)
        );
        // No window rect keeps screen coordinates unchanged.
        assert_eq!(
            normalize_rect(Rect::new(500, 300, 120, 32), None),
            Rect::new(500, 300, 120, 32)
        );
    }

    #[test]
    fn submit_button_names() {
        for n in ["Search", " submit ", "Go", "Send", "OK", "Find", "Submit."] {
            assert!(is_submit_name(n), "{n}");
        }
        for n in [
            "Searchlight",
            "Good",
            "Clear search query",
            "Okay",
            "",
            "Cancel",
            "Search and manage tabs",
            "Search with your voice",
        ] {
            assert!(!is_submit_name(n), "{n}");
        }
    }

    #[test]
    fn popup_items_land_on_the_popup_window() {
        // Qt says the menu is at 937,502; Hyprland shows its window at 890,490.
        let win = Rect::new(890, 490, 141, 100);
        let origin = popup_anchor(Rect::new(937, 502, 141, 100), win);
        let item = normalize_rect(Rect::new(937, 527, 141, 25), Some(origin));
        assert_eq!(item, Rect::new(890, 515, 141, 25));
        assert!(is_on_screen(item, Some(origin)));
        assert!(mostly_visible(item, Some(win)));
        // Popup reported at the window origin (0,0): plain window-relative extents.
        let origin = popup_anchor(Rect::new(0, 0, 141, 100), win);
        assert_eq!(
            normalize_rect(Rect::new(0, 25, 141, 25), Some(origin)),
            Rect::new(890, 515, 141, 25)
        );
    }

    #[test]
    fn mostly_visible_clips_rows_above_the_viewport() {
        let viewport = Some(Rect::new(278, 98, 1596, 960));
        // Fully above the list viewport (hidden under the header bar): dropped.
        assert!(!mostly_visible(Rect::new(302, 38, 1548, 44), viewport));
        // Only 6 px of a 44 px row peeks in: dropped (under 4 px rule passes, 30% rule fails).
        assert!(!mostly_visible(Rect::new(302, 60, 1548, 44), viewport));
        // Half visible: kept, and the caller keeps the real rect.
        assert!(mostly_visible(Rect::new(302, 76, 1548, 44), viewport));
        // Fully inside, and partially below the bottom edge.
        assert!(mostly_visible(Rect::new(302, 500, 1548, 44), viewport));
        assert!(!mostly_visible(Rect::new(302, 1050, 1548, 44), viewport));
        // Thin sliver (< 4 px visible) is dropped even for a tiny-area-ratio-safe element.
        assert!(!mostly_visible(
            Rect::new(302, 95, 1548, 6),
            Some(Rect::new(278, 98, 1596, 3))
        ));
        // No clip: always visible.
        assert!(mostly_visible(Rect::new(0, -500, 10, 10), None));
    }

    #[test]
    fn narrow_clip_intersects_and_ignores_empty_containers() {
        let win_rect = Rect::new(22, 22, 1876, 1036);
        let win = Some(win_rect);
        let list = Rect::new(278, 98, 1596, 960);
        assert_eq!(narrow_clip(win, list), list.intersect(win_rect).unwrap());
        // Zero-height container (GTK4 placeholder panel) keeps the parent clip.
        assert_eq!(narrow_clip(win, Rect::new(280, 46, 1596, 0)), win_rect);
        // Container fully outside its parent clips everything below it.
        let outside = narrow_clip(win, Rect::new(5000, 5000, 10, 10));
        assert!(!mostly_visible(
            Rect::new(5000, 5000, 10, 10),
            Some(outside)
        ));
        assert!(
            is_clip_role("list") && is_clip_role("scroll pane") && !is_clip_role("push button")
        );
        assert!(!wants_clip("list", true, false) && !wants_clip("list", false, true));
    }

    #[test]
    fn drop_stale_links_keeps_bound_row_per_index() {
        let key = |n: &str| -> NodeKey { (Arc::from(":1.1"), obj_path(n)) };
        let link =
            |index: i32, order: usize, n: &str, child_count: usize, named: bool| ParentLink {
                index,
                order,
                key: key(n),
                child_count,
                named,
            };
        // 2 declared children; two ghost rows (index 0, unnamed, no children) alongside real ones.
        let links = vec![
            link(0, 0, "/ghost1", 0, false),
            link(1, 1, "/real1", 4, true),
            link(0, 2, "/real0", 4, true),
            link(0, 3, "/ghost2", 0, false),
            link(7, 4, "/out_of_range", 4, true),
        ];
        let kept = drop_stale_links(links, 2);
        let paths: Vec<_> = kept.iter().map(|l| l.key.1.as_str().to_string()).collect();
        assert_eq!(paths, vec!["/real0", "/real1"]);
        // Fewer or equal links than declared: untouched.
        assert_eq!(
            drop_stale_links(vec![link(0, 0, "/a", 0, false)], 3).len(),
            1
        );
    }

    #[test]
    fn is_on_screen_accepts_negative_origin_multimonitor_without_window_rect() {
        assert!(is_on_screen(Rect::new(-1920, 100, 120, 32), None));
        assert!(is_on_screen(Rect::new(-800, -400, 50, 20), None));
        assert!(!is_on_screen(Rect::new(i32::MIN, 0, 100, 20), None));
        assert!(!is_on_screen(Rect::new(10, 10, 0, 20), None));
        // With a negative-origin window rect, intersection still works accurately.
        let left_monitor_win = Rect::new(-1920, 0, 1920, 1080);
        assert!(is_on_screen(
            Rect::new(-1800, 100, 80, 30),
            Some(left_monitor_win)
        ));
        assert!(!is_on_screen(
            Rect::new(100, 100, 80, 30),
            Some(left_monitor_win)
        ));
    }

    #[test]
    fn formats_slider_range_as_percent_and_guards_non_finite() {
        assert_eq!(format_percent(49151.0, 0.0, 65536.0), "75%");
        assert_eq!(format_percent(5.0, 0.0, 10.0), "50%");
        assert_eq!(format_percent(f64::NAN, 0.0, 10.0), "NaN");
        assert_eq!(format_percent(5.0, 0.0, f64::INFINITY), "5");
        assert_eq!(format_percent(f64::INFINITY, 0.0, 10.0), "inf");
        assert_eq!(format_percent(0.0, f64::MIN, f64::MAX), "0");
        assert_eq!(format_slider_value(5.0, Some(f64::NAN), Some(10.0)), "5");
    }

    #[test]
    fn maps_numeric_roles_to_canonical_names() {
        assert_eq!(role_name_from_id(37), "page tab"); // GTK4 GetRoleName says "tab"
        assert_eq!(role_name_from_id(61), "text"); // GTK4 GetRoleName says "text box"
        assert_eq!(role_name_from_id(43), "push button");
        assert_eq!(role_name_from_id(129), "push button menu");
        assert_eq!(role_name_from_id(76), "autocomplete");
        assert_eq!(role_name_from_id(10), "column header");
        assert_eq!(role_name_from_id(47), "row header");
        assert_eq!(role_name_from_id(42), "progress bar");
        assert_eq!(role_name_from_id(103), "level bar");
        assert_eq!(role_name_from_id(92), "document spreadsheet");
        assert_eq!(role_name_from_id(93), "document presentation");
        assert_eq!(role_name_from_id(94), "document text");
        assert_eq!(role_name_from_id(96), "document email");
        assert_eq!(role_name_from_id(31), "list"); // scroll/clip containers (B7)
        assert_eq!(role_name_from_id(49), "scroll pane");
        assert_eq!(role_name_from_id(65), "tree");
        assert_eq!(role_name_from_id(68), "viewport");
        assert_eq!(role_name_from_id(41), "popup menu");
        assert_eq!(role_name_from_id(54), "status bar");
        // Every AT-SPI role (1..=130) has a name: a missing one silently dropped elements of that
        // role from cache walks (status bars, list boxes, notifications, terminals...).
        for id in 1..=130u32 {
            assert!(
                !role_name_from_id(id).starts_with("role#"),
                "role id {id} has no name"
            );
        }
        assert_eq!(role_name_from_id(9999), "role#9999");

        // Known roles return Cow::Borrowed without allocation.
        assert!(matches!(role_name_from_id(129), Cow::Borrowed(_)));
        assert!(matches!(role_name_from_id(9999), Cow::Owned(_)));
    }

    #[test]
    fn maps_table_document_and_text_roles() {
        for (id, name) in [
            (55, "table"),
            (56, "table cell"),
            (90, "table row"),
            (66, "tree table"),
            (28, "internal frame"),
            (78, "embedded component"),
            (95, "document web"),
            (73, "paragraph"),
            (116, "static"),
            (85, "section"),
            (81, "caption"),
            (29, "label"),
        ] {
            assert_eq!(role_name_from_id(id), name);
        }
        assert!(is_actionable_role("push button menu", ""));
        assert!(is_actionable_role("autocomplete", ""));
        assert!(is_actionable_role("progress bar", ""));
        assert!(is_actionable_role("level bar", ""));
        assert!(is_actionable_role("column header", "Name"));
        assert!(is_actionable_role("row header", "Row 1"));
        assert!(is_actionable_role("table row", ""));
        assert!(is_actionable_role("table cell", ""));
        assert!(is_actionable_role("label", "Hi"));
        assert!(!is_actionable_role("label", "  "));
        assert!(!is_actionable_role("paragraph", ""));
        assert!(!is_actionable_role("section", ""));
        assert!(reads_text_as_name("paragraph") && !reads_text_as_name("section"));
        // `role="status"` messages ("Account created...") live in a status bar's Text.
        assert!(reads_text_as_name("status bar"));
        assert!(uses_description_fallback("push button"));
        assert!(uses_description_fallback("push button menu"));
        assert!(uses_description_fallback("link"));
        assert!(uses_description_fallback("menu item"));
        assert!(!uses_description_fallback("label"));
    }

    #[test]
    fn hidden_workspace_firefox_keeps_only_the_active_tab() {
        let vis = state_bits(&[STATE_VISIBLE]);
        let both = state_bits(&[STATE_VISIBLE, STATE_SHOWING]);
        // Unshown Gecko tab containers are candidates; shown ones and other toolkits aren't.
        assert!(gecko_unshown_tab("internal frame", &vis, true));
        assert!(gecko_unshown_tab("document web", &vis, true));
        assert!(!gecko_unshown_tab("document web", &both, true));
        assert!(!gecko_unshown_tab("document web", &vis, false));
        assert!(!gecko_unshown_tab("push button", &vis, true));
        let t = Some("MCP form test — Mozilla Firefox");
        assert!(is_active_tab_document("MCP form test", t));
        assert!(!is_active_tab_document("New Tab", t));
        assert!(!is_active_tab_document("MCP form", t));
        assert!(!is_active_tab_document("", t));
        assert!(!is_active_tab_document("MCP form test", None));
        assert!(is_active_tab_document("Docs", Some("Docs - Chromium")));
    }

    #[test]
    fn a_renamed_hidden_page_is_found_by_its_old_title_in_the_same_tab_only() {
        let tab = |path: &str, checked| UiElement {
            path: path.into(),
            role: "page tab".into(),
            checked,
            ..Default::default()
        };
        let first = ElementMap::from_elements(vec![tab("/a", true), tab("/b", false)]);
        let second = ElementMap::from_elements(vec![tab("/a", false), tab("/b", true)]);
        let mut titles = PageTitles::default();
        assert_eq!(titles.other("w", "Inbox (1)", &first), None);
        titles.found("w", "Inbox", &first);
        assert_eq!(
            titles.other("w", "Inbox (1)", &first).as_deref(),
            Some("Inbox")
        );
        assert_eq!(titles.other("w", "Inbox", &first), None);
        assert_eq!(titles.other("w", "News", &second), None);
        assert_eq!(titles.other("w2", "Inbox (1)", &first), None);
    }

    #[test]
    fn a_write_is_unnoticed_only_while_the_old_length_is_reported() {
        let write = |before, after| LastWrite {
            at: Instant::now(),
            before,
            after,
            at_end: true,
        };
        assert!(write(0, 5).unnoticed(0));
        assert!(!write(0, 5).unnoticed(5));
        assert!(!write(0, 5).unnoticed(7)); // the app formatted it
        assert!(!write(5, 5).unnoticed(5));
    }

    #[test]
    fn prune_is_lenient_for_gecko_and_documents() {
        let vis = state_bits(&[STATE_VISIBLE]);
        let both = state_bits(&[STATE_VISIBLE, STATE_SHOWING]);
        let none = state_bits(&[]);
        // GTK-style: VISIBLE without SHOWING is hidden (inactive notebook page).
        assert!(should_prune("push button", &vis, 5, false));
        assert!(!should_prune("push button", &both, 5, false));
        // Gecko: VISIBLE alone is enough, but invisible is still pruned.
        assert!(!should_prune("push button", &vis, 5, true));
        assert!(should_prune("push button", &none, 5, true));
        // Document containers are never dropped for lacking SHOWING on non-Gecko.
        for doc in [
            "document web",
            "document frame",
            "document spreadsheet",
            "document presentation",
            "document text",
            "document email",
        ] {
            assert!(!should_prune(doc, &vis, 5, false), "{doc}");
            assert!(should_prune(doc, &vis, 5, true), "{doc}");
        }
        // Gecko: background tabs are VISIBLE but not SHOWING; the active tab is both.
        assert!(should_prune("internal frame", &vis, 4, true));
        assert!(!should_prune("internal frame", &both, 4, true));
        // Shallow/container roots and failed state reads are never pruned.
        assert!(!should_prune("panel", &none, 1, false));
        assert!(!should_prune("frame", &none, 7, false));
        assert!(!should_prune("push button", &[], 7, false));
        assert!(toolkit_omits_showing("Gecko") && !toolkit_omits_showing("GTK"));
    }

    #[test]
    fn opens_modal_scope_handles_aria_alert_and_gecko_modals() {
        let showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING]);
        let modal_showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING, STATE_MODAL]);
        let modal_vis_only = state_bits(&[STATE_VISIBLE, STATE_MODAL]);
        let vis_only = state_bits(&[STATE_VISIBLE]);

        // libadwaita AdwAlertDialog outside document: alert without STATE_MODAL opens modal scope.
        assert!(opens_modal_scope("alert", &showing, false, false));
        // ARIA role="alert" inside a document is NOT modal unless STATE_MODAL is set.
        assert!(!opens_modal_scope("alert", &showing, true, false));
        assert!(opens_modal_scope("alert", &modal_showing, true, false));
        // Gecko modal dialog with only STATE_VISIBLE (no STATE_SHOWING) still opens modal scope.
        assert!(opens_modal_scope("dialog", &modal_vis_only, false, true));
        assert!(opens_modal_scope("dialog", &modal_vis_only, true, true));
        // Non-Gecko modal without STATE_SHOWING is hidden.
        assert!(!opens_modal_scope("dialog", &modal_vis_only, false, false));
        // Gecko non-modal alert without STATE_SHOWING is NOT modal.
        assert!(!opens_modal_scope("alert", &vis_only, false, true));
        // Gecko chrome banners (`alert` without STATE_MODAL) don't hide the page; libadwaita's do scope.
        assert!(!opens_modal_scope("alert", &showing, false, true));
        assert!(opens_modal_scope("alert", &showing, false, false));
    }

    #[test]
    fn select_depth1_windows_filters_multiwindow_and_preserves_dialogs() {
        let showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING]);
        let active_showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING, STATE_ACTIVE]);
        let iconified = state_bits(&[STATE_VISIBLE, STATE_ICONIFIED]);
        let hidden = state_bits(&[STATE_VISIBLE]);

        let candidates = vec![
            Depth1Candidate {
                role: Cow::Borrowed("frame"),
                name: "Window B — Mozilla Firefox".into(),
                states: showing.clone(),
            },
            Depth1Candidate {
                role: Cow::Borrowed("frame"),
                name: "Window A — Mozilla Firefox".into(),
                states: active_showing.clone(),
            },
            Depth1Candidate {
                role: Cow::Borrowed("frame"),
                name: "Minimized".into(),
                states: iconified,
            },
            Depth1Candidate {
                role: Cow::Borrowed("dialog"),
                name: "Save File".into(),
                states: showing.clone(),
            },
            Depth1Candidate {
                role: Cow::Borrowed("dialog"),
                name: "Hidden Dialog".into(),
                states: hidden,
            },
        ];

        // Focused Window A: picks active frame 1 + showing dialog 3, drops Window B, minimized, hidden dialog.
        let win_a = test_window("Window A — Mozilla Firefox", true);
        assert_eq!(
            select_depth1_windows(&candidates, &win_a, false),
            vec![false, true, false, true, false]
        );

        // Unfocused target Window B: ignores STATE_ACTIVE on A, matches title B + preserves showing dialog.
        let win_b = test_window("Window B — Mozilla Firefox", false);
        assert_eq!(
            select_depth1_windows(&candidates, &win_b, false),
            vec![true, false, false, true, false]
        );
    }

    #[test]
    fn matches_app_name_requires_min_length_three() {
        assert!(matches_app_name("firefox", "firefox", "Home"));
        assert!(matches_app_name("nautilus", "org.gnome.Nautilus", "Files"));
        assert!(matches_app_name(
            "Code",
            "code-oss",
            "main.rs - Visual Studio Code"
        ));
        // Short app names (< 3 chars) must never falsely match via substring.
        assert!(!matches_app_name("go", "google-chrome", "Google"));
        assert!(!matches_app_name("a", "nautilus", "a page"));
        assert!(!matches_app_name("", "firefox", "Firefox"));
        // Short class (< 3 chars) must not falsely match longer app names.
        assert!(!matches_app_name("firefox", "x", ""));
    }

    #[test]
    fn toggle_pressed_table_selected_and_static_text_enabled() {
        let pressed = state_bits(&[STATE_PRESSED]);
        let selected = state_bits(&[STATE_SELECTED]);
        let visible_only = state_bits(&[STATE_VISIBLE]);

        assert!(is_checked_state("toggle button", &pressed));
        assert!(!is_checked_state("push button", &pressed));
        assert!(is_checked_state("table row", &selected));
        assert!(is_checked_state("table cell", &selected));

        // Static text roles are always enabled even without ENABLED/SENSITIVE bits.
        assert!(is_enabled_state("paragraph", &visible_only));
        assert!(is_enabled_state("heading", &visible_only));
        assert!(is_enabled_state("label", &visible_only));
        assert!(!is_enabled_state("push button", &visible_only));
    }

    #[test]
    fn unnamed_deriving_parent_bypasses_soft_role_cap() {
        let mut els = Vec::new();
        for i in 0..80 {
            els.push(UiElement {
                id: format!("e{}", i + 1),
                role: "table row".into(),
                name: if i == 79 {
                    String::new() // unnamed row past the 75% mark (75 of 100)
                } else {
                    format!("row-{i}")
                },
                ..Default::default()
            });
        }
        // Unrelated label at len=80 is capped at 75.
        assert_eq!(
            effective_element_cap("label", "unrelated", &els, None, 100),
            75
        );
        // Label under unnamed row 79 bypasses the 75% soft cap so finalize() can derive its name.
        assert_eq!(
            effective_element_cap("label", "report.pdf", &els, Some(79), 100),
            100
        );
        // Label under already-named row 0 stays capped at 75.
        assert_eq!(
            effective_element_cap("label", "extra", &els, Some(0), 100),
            75
        );
    }

    #[test]
    fn cache_walk_prunes_cycles_inactive_windows_and_uses_description_and_interfaces() {
        let bus: Arc<str> = Arc::from(":1.42");
        let root_path = obj_path("/org/a11y/atspi/accessible/root");
        let frame_a = obj_path("/win/a");
        let frame_b = obj_path("/win/b");
        let btn_icon = obj_path("/win/a/icon_btn");
        let slider = obj_path("/win/a/slider");
        let hidden_btn = obj_path("/win/b/hidden_btn");

        let showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING, STATE_ENABLED]);
        let active = state_bits(&[STATE_VISIBLE, STATE_SHOWING, STATE_ACTIVE]);

        // Build via indexed cache format (also tests cycle resistance + index ordering).
        let items: Vec<RawCacheItemIndexed> = vec![
            (
                (bus.to_string(), root_path.clone()),
                (bus.to_string(), root_path.clone()),
                ("".into(), obj_path(ATSPI_NULL_PATH)),
                0,
                2,
                vec!["org.a11y.atspi.Accessible".into()],
                "DemoApp".into(),
                75, // application
                String::new(),
                vec![],
            ),
            (
                (bus.to_string(), frame_b.clone()),
                (bus.to_string(), root_path.clone()),
                (bus.to_string(), root_path.clone()),
                0,
                1,
                vec!["org.a11y.atspi.Accessible".into()],
                "Other Window".into(),
                23, // frame
                String::new(),
                showing.clone(),
            ),
            (
                (bus.to_string(), frame_a.clone()),
                (bus.to_string(), root_path.clone()),
                (bus.to_string(), root_path.clone()),
                1,
                2,
                vec!["org.a11y.atspi.Accessible".into()],
                "Target Window".into(),
                23, // frame
                String::new(),
                active,
            ),
            (
                (bus.to_string(), hidden_btn),
                (bus.to_string(), root_path.clone()),
                (bus.to_string(), frame_b),
                0,
                0,
                vec!["org.a11y.atspi.Component".into()],
                "Leaked Button".into(),
                43, // push button
                String::new(),
                showing.clone(),
            ),
            (
                (bus.to_string(), slider),
                (bus.to_string(), root_path.clone()),
                (bus.to_string(), frame_a.clone()),
                1,
                0,
                vec![
                    "org.a11y.atspi.Component".into(),
                    "org.a11y.atspi.Value".into(),
                ],
                "Volume".into(),
                51, // slider
                String::new(),
                showing.clone(),
            ),
            (
                (bus.to_string(), btn_icon),
                (bus.to_string(), root_path.clone()),
                (bus.to_string(), frame_a),
                0, // index 0 -> ordered before slider (index 1)
                0,
                vec!["org.a11y.atspi.Component".into()],
                String::new(), // empty name -> falls back to Description
                129,           // push button menu
                "Main Menu".into(),
                showing,
            ),
        ];

        let cache = build_cache_from_indexed_items(items, &bus);
        let app_node = NodeRef {
            bus_name: Arc::clone(&bus),
            path: root_path,
            depth: 0,
            parent_el: None,
            modal: None,
            lenient_showing: false,
            in_document: false,
            clip: None,
            origin: None,
            window_title: None,
        };
        let win = test_window("Target Window", true);
        let (cands, modals, visited, _) = cache_walk_candidates(
            &cache,
            &app_node,
            Some(&win),
            &[],
            DEFAULT_MAX_DEPTH,
            MAX_NODES_VISITED,
        )
        .expect("complete cache walk");

        assert!(modals.is_empty());
        assert_eq!(visited, 4); // root + frame_a + btn_icon + slider (frame_b pruned!)
        assert_eq!(cands.len(), 2);
        // Sorted by index_in_parent: icon button (0) then slider (1).
        assert_eq!(cands[0].role, "push button menu");
        assert_eq!(cands[0].name, "Main Menu");
        assert_eq!(cands[0].fetch_value, ValueFetchKind::None);
        assert_eq!(cands[1].role, "slider");
        assert_eq!(cands[1].name, "Volume");
        assert_eq!(cands[1].fetch_value, ValueFetchKind::SliderReadout);
    }

    /// Main frame + child dialog of one app. Elements carry the origin of their OWN toplevel, and
    /// a dialog target does not drag in the main frame's widgets (Qt menu bar quirk).
    #[test]
    fn cache_walk_gives_each_toplevel_its_own_origin() {
        let bus: Arc<str> = Arc::from(":1.7");
        let root = obj_path("/root");
        let main = obj_path("/main");
        let dlg = obj_path("/dlg");
        let menu = obj_path("/main/menu");
        let cancel = obj_path("/dlg/cancel");
        let showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING, STATE_ENABLED]);
        let item = |path: &OwnedObjectPath,
                    parent: &OwnedObjectPath,
                    idx: i32,
                    kids: i32,
                    name: &str,
                    role: u32|
         -> RawCacheItemIndexed {
            (
                (bus.to_string(), path.clone()),
                (bus.to_string(), root.clone()),
                (bus.to_string(), parent.clone()),
                idx,
                kids,
                vec!["org.a11y.atspi.Component".into()],
                name.into(),
                role,
                String::new(),
                showing.clone(),
            )
        };
        let build = || {
            build_cache_from_indexed_items(
                vec![
                    item(&root, &root, 0, 2, "vlc", 75),
                    item(&main, &root, 0, 1, "Main", 23),
                    item(&dlg, &root, 1, 1, "Open files", 16),
                    item(&menu, &main, 0, 0, "Media", 35),
                    item(&cancel, &dlg, 0, 0, "Cancel", 43),
                ],
                &bus,
            )
        };
        let app_node = NodeRef {
            bus_name: Arc::clone(&bus),
            path: root.clone(),
            depth: 0,
            parent_el: None,
            modal: None,
            lenient_showing: false,
            in_document: false,
            clip: None,
            origin: None,
            window_title: None,
        };
        let main_rect = Rect::new(22, 22, 1876, 1036);
        let dlg_rect = Rect::new(623, 279, 654, 443);
        let tops = vec![
            ("main".to_string(), main_rect),
            ("open files".to_string(), dlg_rect),
        ];

        // Main window picked (focus lag): the dialog's button still gets the DIALOG origin.
        let mut main_win = test_window("Main", true);
        main_win.rect = main_rect;
        let mut app = app_node.clone();
        app.origin = Some(main_rect);
        let (cands, _, _, _) = cache_walk_candidates(
            &build(),
            &app,
            Some(&main_win),
            &tops,
            DEFAULT_MAX_DEPTH,
            MAX_NODES_VISITED,
        )
        .expect("walk");
        let origin_of = |n: &str| cands.iter().find(|c| c.name == n).and_then(|c| c.origin);
        assert_eq!(origin_of("Cancel"), Some(dlg_rect));
        assert_eq!(origin_of("Media"), Some(main_rect));

        // Dialog picked: the main frame's menu bar is left out.
        let mut dlg_win = test_window("Open files", true);
        dlg_win.rect = dlg_rect;
        app.origin = Some(dlg_rect);
        let (cands, _, _, _) = cache_walk_candidates(
            &build(),
            &app,
            Some(&dlg_win),
            &tops,
            DEFAULT_MAX_DEPTH,
            MAX_NODES_VISITED,
        )
        .expect("walk");
        assert!(cands.iter().any(|c| c.name == "Cancel"));
        assert!(!cands.iter().any(|c| c.name == "Media"));

        // GTK3 lists that manage their descendants report child count -1 and none of their rows
        // are cached: the cache walk must give up (live walk) instead of seeing an empty list.
        let list = obj_path("/main/list");
        let gtk3 = build_cache_from_indexed_items(
            vec![
                item(&root, &root, 0, 1, "app", 75),
                item(&main, &root, 0, 1, "Main", 23),
                item(&list, &main, 0, -1, "", 98),
            ],
            &bus,
        );
        let mut main_win = test_window("Main", true);
        main_win.rect = main_rect;
        app.origin = Some(main_rect);
        assert!(
            cache_walk_candidates(
                &gtk3,
                &app,
                Some(&main_win),
                &[],
                DEFAULT_MAX_DEPTH,
                MAX_NODES_VISITED
            )
            .is_none()
        );
    }

    #[test]
    fn named_zero_size_native_elements_count_as_not_laid_out() {
        assert!(not_laid_out(
            Rect::new(20, 83, 0, 0),
            false,
            "INV-207: $91.70"
        ));
        assert!(!not_laid_out(Rect::new(20, 83, 0, 0), false, "  "));
        assert!(!not_laid_out(Rect::new(20, 83, 0, 0), true, "Gecko"));
        assert!(!not_laid_out(Rect::new(20, 83, 40, 0), false, "thin"));
    }

    #[test]
    fn combo_popup_items_bypass_the_on_screen_filter() {
        let el = |role: &str| UiElement {
            role: role.into(),
            ..Default::default()
        };
        let mut menu = el("menu");
        menu.parent = Some(0);
        let mut orphan_menu = el("menu");
        orphan_menu.parent = Some(1);
        let els = vec![el("combo box"), el("push button"), menu, orphan_menu];
        assert!(is_combo_popup_item("menu item", Some(2), &els));
        assert!(!is_combo_popup_item("menu item", Some(3), &els));
        assert!(is_combo_popup_item("menu item", Some(0), &els));
        assert!(is_combo_popup_item("radio menu item", Some(0), &els));
        assert!(!is_combo_popup_item("menu item", Some(1), &els));
        assert!(!is_combo_popup_item("menu item", None, &els));
        assert!(!is_combo_popup_item("push button", Some(0), &els));
    }

    #[test]
    fn editable_focus_detection() {
        let focused = state_bits(&[STATE_FOCUSED, STATE_SHOWING]);
        let editable = state_bits(&[STATE_FOCUSED, STATE_EDITABLE]);
        assert!(is_editable_focus("entry", &focused, &[]));
        assert!(is_editable_focus("terminal", &focused, &[]));
        assert!(is_editable_focus("document web", &focused, &[]));
        assert!(is_editable_focus("section", &editable, &[]));
        assert!(is_editable_focus(
            "combo box",
            &focused,
            &["org.a11y.atspi.EditableText".to_string()]
        ));
        assert!(!is_editable_focus("push button", &focused, &[]));
        assert!(!is_editable_focus("combo box", &focused, &[]));
    }

    #[test]
    fn focus_editable_in_distinguishes_editable_non_editable_and_none() {
        let bus: Arc<str> = Arc::from(":1.1");
        let item = |role: u32, bits: &[usize]| CachedItem {
            bus: Arc::clone(&bus),
            path: obj_path("/x"),
            children: vec![],
            interfaces: vec![],
            name: String::new(),
            role,
            description: String::new(),
            states: state_bits(bits),
            declared_child_count: None,
        };
        let button = item(43, &[STATE_FOCUSED, STATE_SHOWING]);
        let entry = item(79, &[STATE_FOCUSED, STATE_SHOWING]);
        let idle = item(43, &[STATE_SHOWING]);
        assert_eq!(role_name_from_id(79), "entry");
        assert_eq!(focus_editable_in([&button, &idle].into_iter()), Some(false));
        assert_eq!(focus_editable_in([&button, &entry].into_iter()), Some(true));
        assert_eq!(focus_editable_in([&idle].into_iter()), None);
    }

    #[test]
    fn stale_shadow_margin_is_taken_off_the_origin() {
        let win = Rect::new(100, 50, 1280, 800);
        let o = undo_inset(Rect::new(20, 20, 1280, 800), win).unwrap();
        // An element at the frame's corner lands on the window's corner; the far edge stays.
        assert_eq!(
            normalize_rect(Rect::new(20, 20, 10, 10), Some(o)),
            Rect::new(100, 50, 10, 10)
        );
        assert_eq!(o.x + o.width as i32, win.x + win.width as i32);
        assert_eq!(undo_inset(Rect::new(0, 0, 1280, 800), win), None);
        assert_eq!(undo_inset(Rect::new(20, 20, 400, 300), win), None);
        assert_eq!(undo_inset(Rect::new(100, 50, 1280, 800), win), None);
    }

    #[test]
    fn qt_origin_starts_below_the_titlebar_qt_draws() {
        // Measured on GNOME 51 with Qt 5.15.
        let win = Rect::new(347, 100, 906, 733);
        let content = Rect::new(0, 0, 900, 700);
        assert_eq!(
            qt_titlebar_inset(content, win),
            Some(Rect::new(350, 130, 900, 700))
        );
        // Maximized: a titlebar, but no borders.
        assert_eq!(
            qt_titlebar_inset(Rect::new(0, 0, 1600, 840), Rect::new(0, 30, 1600, 870)),
            Some(Rect::new(0, 60, 1600, 840))
        );
        // No titlebar, a hidden window with a stale size, a frame that isn't the window.
        assert_eq!(qt_titlebar_inset(content, Rect::new(5, 5, 900, 700)), None);
        assert_eq!(qt_titlebar_inset(content, Rect::new(5, 5, 640, 480)), None);
        assert_eq!(qt_titlebar_inset(content, Rect::new(5, 5, 1600, 900)), None);
        assert!(frame_inset_fix("Qt").is_some());
        assert!(frame_inset_fix("GTK").is_none());
    }

    #[test]
    fn screen_origin_rejects_degenerate_extents() {
        assert!(usable_screen_origin(Rect::new(0, 0, 300, 200)).is_none());
        assert!(usable_screen_origin(Rect::new(10, 10, 0, 200)).is_none());
        assert!(usable_screen_origin(Rect::new(623, 279, 654, 443)).is_some());
    }

    #[test]
    fn toplevel_origins_match_by_title_within_same_pid() {
        let mut main = test_window("Main", false);
        main.rect = Rect::new(22, 22, 800, 600);
        let mut dlg = test_window("Open files", true);
        dlg.rect = Rect::new(100, 100, 300, 200);
        let mut other = test_window("Open files", false);
        other.pid = Some(999);
        other.rect = Rect::new(5, 5, 5, 5);
        let tops = toplevel_origins(Some(&main), &[main.clone(), dlg.clone(), other]);
        assert_eq!(tops.len(), 2);
        assert_eq!(origin_for(" OPEN files ", &tops, None), Some(dlg.rect));
        assert_eq!(
            origin_for("unknown", &tops, Some(main.rect)),
            Some(main.rect)
        );
        assert!(toplevel_origins(None, &[main]).is_empty());
    }

    #[test]
    fn cache_walk_guards_against_cycles() {
        let bus: Arc<str> = Arc::from(":1.99");
        let root = obj_path("/root");
        let frame = obj_path("/frame");
        let btn = obj_path("/btn");
        let showing = state_bits(&[STATE_VISIBLE, STATE_SHOWING]);

        // Cycle: btn lists frame as its child!
        let items: Vec<RawCacheItemChildren> = vec![
            (
                (bus.to_string(), root.clone()),
                (bus.to_string(), root.clone()),
                ("".into(), obj_path(ATSPI_NULL_PATH)),
                vec![(bus.to_string(), frame.clone())],
                vec![],
                "App".into(),
                75,
                String::new(),
                vec![],
            ),
            (
                (bus.to_string(), frame.clone()),
                (bus.to_string(), root.clone()),
                (bus.to_string(), root.clone()),
                vec![(bus.to_string(), btn.clone())],
                vec![],
                "Win".into(),
                23,
                String::new(),
                showing.clone(),
            ),
            (
                (bus.to_string(), btn),
                (bus.to_string(), root.clone()),
                (bus.to_string(), frame.clone()),
                vec![(bus.to_string(), frame)], // back-edge cycle!
                vec!["org.a11y.atspi.Component".into()],
                "OK".into(),
                43,
                String::new(),
                showing,
            ),
        ];

        let cache = build_cache_from_children_items(items, &bus);
        let app_node = NodeRef {
            bus_name: Arc::clone(&bus),
            path: root,
            depth: 0,
            parent_el: None,
            modal: None,
            lenient_showing: false,
            in_document: false,
            clip: None,
            origin: None,
            window_title: None,
        };
        let (cands, _, visited, _) = cache_walk_candidates(
            &cache,
            &app_node,
            None,
            &[],
            DEFAULT_MAX_DEPTH,
            MAX_NODES_VISITED,
        )
        .expect("cycle must terminate cleanly");
        assert_eq!(visited, 3);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].name, "OK");
    }

    #[test]
    fn clamps_text_ranges_to_character_count() {
        assert_eq!(clamp_text_end(5, 41), 5); // short value: never ask past the end
        assert_eq!(clamp_text_end(100, 41), 41);
        assert_eq!(clamp_text_end(41, 41), 41);
        assert_eq!(clamp_text_end(0, 41), 0);
        assert_eq!(clamp_text_end(-3, 41), 0);
        assert_eq!(strip_object_chars("a\u{fffc} b\u{fffc}"), "a b");
        assert_eq!(strip_object_chars("plain"), "plain");
    }

    #[test]
    fn checks_state_bits_and_single_pass_truncation() {
        let states = state_bits(&[STATE_VISIBLE, STATE_SHOWING]);
        assert!(has_state(&states, STATE_VISIBLE));
        assert!(has_state(&states, STATE_SHOWING));
        assert!(!has_state(&states, STATE_DEFUNCT));

        assert_eq!(truncate_clean("  Hello   world  ", 20), "Hello world");
        assert_eq!(truncate_clean("abcdefghij", 5), "abcd…");
        assert_eq!(truncate_clean("abcde", 5), "abcde");
        assert_eq!(truncate_clean("abcde   ", 5), "abcde");
        assert_eq!(truncate_clean("abcd ef", 5), "abcd…");
        assert_eq!(truncate_clean("abc def", 5), "abc …");
        assert_eq!(truncate_clean("   ", 5), "");
        assert_eq!(truncate_clean("abc", 1), "…");
        assert_eq!(truncate_clean("abc", 0), "");
        assert_eq!(truncate_clean("éééééé", 3), "éé…");
    }

    #[test]
    fn state_bits_match_atspi_header() {
        assert_eq!(STATE_ACTIVE, 1);
        assert_eq!(STATE_DEFUNCT, 6);
        assert_eq!(STATE_ENABLED, 8);
        assert_eq!(STATE_FOCUSED, 12);
        assert_eq!(STATE_ICONIFIED, 15);
        assert_eq!(STATE_PRESSED, 20);
        assert_eq!(STATE_SELECTED, 23);
        assert_eq!(STATE_SENSITIVE, 24);
        assert_eq!(STATE_SHOWING, 25);
        assert_eq!(STATE_VISIBLE, 30);

        let word = (1u32 << 30) | (1u32 << 25) | (1u32 << 8) | (1u32 << 12) | (1u32 << 24);
        let states = vec![word, 0];
        assert!(has_state(&states, STATE_VISIBLE));
        assert!(has_state(&states, STATE_SHOWING));
        assert!(has_state(&states, STATE_ENABLED));
        assert!(has_state(&states, STATE_SENSITIVE));
        assert!(has_state(&states, STATE_FOCUSED));
        assert!(!has_state(&states, STATE_DEFUNCT));

        // COLLAPSED (bit 5) must not be mistaken for DEFUNCT.
        let collapsed = vec![1u32 << 5, 0];
        assert!(!has_state(&collapsed, STATE_DEFUNCT));
        let defunct = vec![1u32 << 6, 0];
        assert!(has_state(&defunct, STATE_DEFUNCT));
    }

    #[test]
    fn element_text_formats_and_caps() {
        let t = ElementText {
            name: "Save".into(),
            text: Some("abcdefghij".into()),
            value: Some(5.0),
            contents: None,
        };
        assert_eq!(t.format(100), "name: Save\ntext: abcdefghij\nvalue: 5");
        let row = ElementText {
            name: "Order #4821".into(),
            contents: Some("Order #4821 | $167.00 | Details | Shipped via UPS".into()),
            ..Default::default()
        };
        assert!(
            row.format(200)
                .ends_with("contents: Order #4821 | $167.00 | Details | Shipped via UPS")
        );
        assert_eq!(t.format(4), "name: Save\ntext: abcd…\nvalue: 5");
        assert_eq!(
            ElementText {
                name: "x".into(),
                ..Default::default()
            }
            .format(10),
            "name: x"
        );
        assert_eq!(MAX_NAME_CHARS, 40);
    }

    #[test]
    fn choose_press_action_respects_explicit_and_priority_order() {
        // Priority order prefers `click` over earlier non-preferred or lower-priority actions.
        let actions = vec![
            "showMenu".to_string(),
            "Toggle".to_string(),
            "Click".to_string(),
        ];
        assert_eq!(
            choose_press_action(&actions, None, None).unwrap(),
            Some((2, "Click".to_string()))
        );

        // Explicit action matches case-insensitively regardless of priority.
        assert_eq!(
            choose_press_action(&actions, Some("SHOWMENU"), None).unwrap(),
            Some((0, "showMenu".to_string()))
        );
        assert_eq!(
            choose_press_action(&actions, Some(" toggle "), None).unwrap(),
            Some((1, "Toggle".to_string()))
        );

        // Explicit miss fails and lists available actions.
        let err = choose_press_action(&actions, Some("expand"), None).unwrap_err();
        assert!(
            err.contains("expand") && err.contains("showMenu, Toggle, Click"),
            "{err}"
        );

        // An explicit miss on a dropdown says how to pick an option in the background.
        let err =
            choose_press_action(&["click".into()], Some("select"), Some("combo box")).unwrap_err();
        assert!(err.contains("desktop_type the option's name"), "{err}");

        // Empty actions: explicit fails, default returns Ok(None) so SelectChild / pointer can run.
        let empty: Vec<String> = Vec::new();
        assert!(choose_press_action(&empty, Some("click"), None).is_err());
        assert_eq!(choose_press_action(&empty, None, None).unwrap(), None);

        // Check full priority chain: click > press > activate > jump > open > toggle > check > uncheck.
        let chain = [
            "uncheck", "check", "toggle", "open", "jump", "activate", "press", "click",
        ];
        for start in 0..chain.len() {
            let sub: Vec<String> = chain[..=start].iter().map(|s| (*s).to_string()).collect();
            let expected = chain[start];
            let (_, got) = choose_press_action(&sub, None, None).unwrap().unwrap();
            assert_eq!(got, expected);
        }

        // "Show Menu" is the default only for menu roles.
        let qt_menu = vec!["Show Menu".to_string()];
        assert_eq!(
            choose_press_action(&qt_menu, None, Some("button")).unwrap(),
            None
        );
        assert_eq!(
            choose_press_action(&qt_menu, None, Some("menu")).unwrap(),
            Some((0, "Show Menu".to_string()))
        );
        let both = vec!["showMenu".to_string(), "press".to_string()];
        assert_eq!(
            choose_press_action(&both, None, Some("menu item")).unwrap(),
            Some((1, "press".to_string()))
        );
    }

    #[test]
    fn insert_text_len_uses_utf16_for_qt_and_utf8_bytes_for_gtk() {
        let s = "—héllo日本語🚀"; // 10 scalar chars, 11 UTF-16 units, 22 UTF-8 bytes
        assert_eq!(insert_text_len("hello", Some("Qt")).unwrap(), 5);
        assert_eq!(insert_text_len(s, Some("Qt")).unwrap(), 11);
        assert_eq!(insert_text_len(s, Some("qt")).unwrap(), 11);
        assert_eq!(insert_text_len(s, Some("GTK")).unwrap(), 22);
        assert_eq!(insert_text_len(s, Some("gtk")).unwrap(), 22);
        assert_eq!(insert_text_len(s, None).unwrap(), 22);
    }
}
