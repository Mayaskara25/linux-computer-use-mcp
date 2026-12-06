pub mod element_map;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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
const MAX_NAME_CHARS: usize = 40;
const MAX_VALUE_CHARS: usize = 40;
const NODE_CALL_TIMEOUT: Duration = Duration::from_millis(500);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

// AT-SPI2 state bit positions: values of `AtspiStateType` in
// /usr/include/at-spi-2.0/atspi/atspi-constants.h (ATSPI_STATE_DEFUNCT = 6, ...).
const STATE_CHECKED: usize = 4;
const STATE_COLLAPSED: usize = 5;
const STATE_DEFUNCT: usize = 6;
const STATE_EDITABLE: usize = 7;
const STATE_ENABLED: usize = 8;
const STATE_EXPANDED: usize = 10;
const STATE_FOCUSED: usize = 12;
const STATE_MODAL: usize = 16;
const STATE_SELECTED: usize = 23;
const STATE_SENSITIVE: usize = 24;
const STATE_SHOWING: usize = 25;
const STATE_VISIBLE: usize = 30;

static A11Y_ENABLE_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Best-effort, once per process: set `org.a11y.Status.IsEnabled = true` on the session bus so
/// toolkits (Chromium/Electron, Qt) that watch this flag start exposing their accessibility tree.
/// Errors are logged to stderr only.
async fn enable_a11y_status(session: &zbus::Connection) {
    if A11Y_ENABLE_ATTEMPTED.swap(true, Ordering::SeqCst) {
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
    if let Err(err) = res {
        eprintln!("linux-desktop-mcp: could not set org.a11y.Status.IsEnabled: {err}");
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
}

/// Output of an AT-SPI2 window snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotResult {
    pub matched_app: Option<String>,
    pub visited_nodes: usize,
    pub elements: ElementMap,
}

/// Roles that can open a modal scope (`STATE_MODAL` + showing).
fn is_modal_role(role: &str) -> bool {
    matches!(role, "dialog" | "alert" | "file chooser")
}

/// Full (untruncated) readout of one element, see [`A11yClient::element_text`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ElementText {
    pub name: String,
    pub text: Option<String>,
    pub value: Option<f64>,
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
        out
    }
}

#[derive(Debug, Clone)]
struct NodeRef {
    bus_name: String,
    path: OwnedObjectPath,
    depth: usize,
    /// Nearest ancestor that became an element (index into the element list).
    parent_el: Option<usize>,
    /// Innermost enclosing modal dialog (index into the modal list).
    modal: Option<usize>,
    /// The owning toolkit never sets `STATE_SHOWING` (Gecko), so only `STATE_VISIBLE` is required.
    lenient_showing: bool,
}

#[derive(Debug)]
struct NodeData {
    node: NodeRef,
    role: String,
    name: String,
    states: Vec<u32>,
    children: Vec<(String, OwnedObjectPath)>,
    extents: Option<Rect>,
    value: Option<String>,
}

impl A11yClient {
    /// Discover the session AT-SPI2 bus address via `org.a11y.Bus.GetAddress` and
    /// open a persistent `zbus::Connection` to it.
    pub async fn connect() -> Result<Self> {
        let session = zbus::Connection::session()
            .await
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

        Ok(Self { conn })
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
        tokio::time::timeout(
            SNAPSHOT_TIMEOUT,
            self.snapshot_window_inner(window, max_elements, max_depth),
        )
        .await
        .context("AT-SPI2 snapshot timed out (5s)")?
    }

    async fn snapshot_window_inner(
        &self,
        window: Option<&WindowInfo>,
        max_elements: usize,
        max_depth: usize,
    ) -> Result<SnapshotResult> {
        let root_children = get_children(
            &self.conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
        )
        .await
        .context("Failed to list registered AT-SPI2 applications")?;

        let (start_nodes, matched_app) = self.select_target_apps(&root_children, window).await;

        let mut start_nodes = start_nodes;
        let toolkits = futures_toolkits(&self.conn, &start_nodes).await;
        for (node, toolkit) in start_nodes.iter_mut().zip(toolkits) {
            node.lenient_showing = toolkit_omits_showing(&toolkit);
        }
        let mut queue: VecDeque<NodeRef> = start_nodes.into();
        let mut elements: Vec<UiElement> = Vec::with_capacity(max_elements.min(256));
        let mut modals: Vec<String> = Vec::new();
        let mut visited_nodes = 0usize;
        let window_rect = window.map(|w| w.rect);

        while !queue.is_empty()
            && elements.len() < max_elements
            && visited_nodes < MAX_NODES_VISITED
        {
            let batch_limit = MAX_CONCURRENT_QUERIES.min(MAX_NODES_VISITED - visited_nodes);
            let mut batch_nodes = Vec::with_capacity(batch_limit);
            for _ in 0..batch_limit {
                let Some(node) = queue.pop_front() else {
                    break;
                };
                visited_nodes += 1;
                batch_nodes.push(node);
            }

            let batch_len = batch_nodes.len();
            let mut set = JoinSet::new();
            for (slot, node) in batch_nodes.into_iter().enumerate() {
                let conn = self.conn.clone();
                let want_children = node.depth < max_depth;
                let has_window_rect = window_rect.is_some();
                set.spawn(async move {
                    let res = tokio::time::timeout(
                        NODE_CALL_TIMEOUT,
                        fetch_node_data(conn, node, want_children, has_window_rect),
                    )
                    .await
                    .ok()
                    .flatten();
                    (slot, res)
                });
            }

            // Collect results by original queue slot so `e1..eN` IDs stay deterministic.
            let mut ordered: Vec<Option<NodeData>> = (0..batch_len).map(|_| None).collect();
            while let Some(joined) = set.join_next().await {
                if let Ok((slot, data)) = joined {
                    ordered[slot] = data;
                }
            }

            for data in ordered.into_iter().flatten() {
                // libadwaita's AdwAlertDialog is an in-window `alert` without STATE_MODAL,
                // yet it blocks the window, so a showing alert always opens a modal scope.
                let my_modal = if is_modal_role(&data.role)
                    && (has_state(&data.states, STATE_MODAL) || data.role == "alert")
                    && has_state(&data.states, STATE_SHOWING)
                {
                    modals.push(truncate_clean(&data.name, MAX_NAME_CHARS));
                    Some(modals.len() - 1)
                } else {
                    data.node.modal
                };
                let mut child_parent = data.node.parent_el;

                // Static text and table cells are lowest priority: they may not crowd out controls.
                let cap = if element_map::is_soft_role(&data.role) {
                    max_elements * 3 / 4
                } else {
                    max_elements
                };
                if elements.len() < cap
                    && is_actionable_role(&data.role, &data.name)
                    && let Some(raw_rect) = data.extents
                {
                    let rect = normalize_rect(raw_rect, window_rect);
                    if rect.is_non_empty() && is_on_screen(rect, window_rect) {
                        let id = format!("e{}", elements.len() + 1);
                        child_parent = Some(elements.len());
                        elements.push(UiElement {
                            id,
                            bus: data.node.bus_name.clone(),
                            path: data.node.path.as_str().to_string(),
                            role: data.role.clone(),
                            name: truncate_clean(&data.name, MAX_NAME_CHARS),
                            rect,
                            depth: data.node.depth,
                            focused: has_state(&data.states, STATE_FOCUSED),
                            // GTK often sets only SENSITIVE (not ENABLED); treat either as enabled.
                            enabled: data.states.is_empty()
                                || has_state(&data.states, STATE_ENABLED)
                                || has_state(&data.states, STATE_SENSITIVE),
                            // Selected tabs / list items render with the same ✓ flag as checked boxes.
                            checked: has_state(&data.states, STATE_CHECKED)
                                || (matches!(
                                    data.role.as_str(),
                                    "page tab" | "list item" | "tree item"
                                ) && has_state(&data.states, STATE_SELECTED)),
                            expanded: if has_state(&data.states, STATE_EXPANDED) {
                                Some(true)
                            } else if has_state(&data.states, STATE_COLLAPSED) {
                                Some(false)
                            } else {
                                None
                            },
                            value: data.value.clone(),
                            parent: data.node.parent_el,
                            modal: my_modal,
                        });
                    }
                }

                if data.node.depth < max_depth {
                    for (child_bus, child_path) in data.children {
                        if child_bus.is_empty() {
                            continue;
                        }
                        queue.push_back(NodeRef {
                            bus_name: child_bus,
                            path: child_path,
                            depth: data.node.depth + 1,
                            parent_el: child_parent,
                            modal: my_modal,
                            lenient_showing: data.node.lenient_showing,
                        });
                    }
                }
            }
        }

        Ok(SnapshotResult {
            matched_app,
            visited_nodes,
            elements: ElementMap::from_elements(element_map::finalize(elements))
                .with_modals(modals),
        })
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
                get_text_prefix(&self.conn, bus, path, limit),
                get_value(&self.conn, bus, path)
            )
        };
        let (name, text, value) = tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .context("AT-SPI2 text read timed out (2s)")?;
        Ok(ElementText {
            name,
            text: text.filter(|t| !t.is_empty()),
            value,
        })
    }

    async fn select_target_apps(
        &self,
        root_children: &[(String, OwnedObjectPath)],
        window: Option<&WindowInfo>,
    ) -> (Vec<NodeRef>, Option<String>) {
        let Some(win) = window else {
            let all = root_children
                .iter()
                .map(|(b, p)| NodeRef {
                    bus_name: b.clone(),
                    path: p.clone(),
                    depth: 0,
                    parent_el: None,
                    modal: None,
                    lenient_showing: false,
                })
                .collect();
            return (all, None);
        };

        let mut set = JoinSet::new();
        for (slot, (bus, path)) in root_children.iter().enumerate() {
            let conn = self.conn.clone();
            let bus = bus.clone();
            let path = path.clone();
            set.spawn(async move {
                let (pid, name) = tokio::join!(
                    get_bus_pid(&conn, &bus),
                    get_name(&conn, &bus, path.as_str())
                );
                (slot, bus, path, pid, name)
            });
        }

        let mut apps = Vec::with_capacity(root_children.len());
        while let Some(res) = set.join_next().await {
            if let Ok(item) = res {
                apps.push(item);
            }
        }
        apps.sort_by_key(|(slot, _, _, _, _)| *slot);

        // 1. Exact PID match (fastest and most reliable on Linux/Wayland).
        if let Some(target_pid) = win.pid
            && let Some((_, bus, path, _, name)) = apps
                .iter()
                .find(|(_, _, _, pid, _)| *pid == Some(target_pid as u32))
        {
            let label = if name.is_empty() {
                bus.clone()
            } else {
                name.clone()
            };
            return (
                vec![NodeRef {
                    bus_name: bus.clone(),
                    path: path.clone(),
                    depth: 0,
                    parent_el: None,
                    modal: None,
                    lenient_showing: false,
                }],
                Some(label),
            );
        }

        // 2. Fallback: case-insensitive match on window class or title.
        let class_lower = win.class.to_ascii_lowercase();
        let title_lower = win.title.to_ascii_lowercase();
        if let Some((_, bus, path, _, name)) = apps.iter().find(|(_, _, _, _, name)| {
            let n = name.to_ascii_lowercase();
            !n.is_empty()
                && ((!class_lower.is_empty()
                    && (n.contains(&class_lower) || class_lower.contains(&n)))
                    || (!title_lower.is_empty() && title_lower.contains(&n)))
        }) {
            return (
                vec![NodeRef {
                    bus_name: bus.clone(),
                    path: path.clone(),
                    depth: 0,
                    parent_el: None,
                    modal: None,
                    lenient_showing: false,
                }],
                Some(name.clone()),
            );
        }

        (Vec::new(), None)
    }
}

/// Two-stage node fetch: check `(Role, State)` first so defunct/invisible subtrees
/// are pruned *before* fetching expensive `Name`, `GetChildren`, or `GetExtents`.
async fn fetch_node_data(
    conn: zbus::Connection,
    node: NodeRef,
    want_children: bool,
    has_window_rect: bool,
) -> Option<NodeData> {
    let bus = node.bus_name.as_str();
    let path = node.path.as_str();

    let (role, states) = tokio::join!(get_role_name(&conn, bus, path), get_state(&conn, bus, path));
    let mut role = role?;
    // GTK4 exposes editable text views as an unnamed `text`; treat them as inputs.
    if role == "text" && has_state(&states, STATE_EDITABLE) {
        role = "entry".to_string();
    }

    if has_state(&states, STATE_DEFUNCT) {
        return None;
    }

    if should_prune(&role, &states, node.depth, node.lenient_showing) {
        return None;
    }

    let maybe_actionable = is_potentially_actionable_role(&role);
    let coord_type: u32 = if has_window_rect { 1 } else { 0 }; // 1 = WINDOW, 0 = SCREEN

    let wants_name = maybe_actionable || is_modal_role(&role);
    let (name, children, extents, value) = tokio::join!(
        async {
            if !wants_name {
                return String::new();
            }
            let name = get_name(&conn, bus, path).await;
            // Firefox `<pre>`/paragraphs and some labels carry their text only in the Text
            // interface: one extra call, only for these roles and only when the name is empty.
            if name.trim().is_empty() && reads_text_as_name(&role) {
                return get_text_all(&conn, bus, path).await.unwrap_or_default();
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
            if maybe_actionable {
                get_extents(&conn, bus, path, coord_type).await
            } else {
                None
            }
        },
        async {
            match role.as_str() {
                // Firefox's URL bar is a `combo box` with a Text interface; GTK combos have none.
                "entry" | "combo box" => {
                    get_text_prefix(&conn, bus, path, (MAX_VALUE_CHARS + 1) as i32)
                        .await
                        .map(|t| truncate_clean(&t, MAX_VALUE_CHARS))
                        .filter(|t| !t.is_empty())
                }
                "slider" => get_slider_readout(&conn, bus, path).await,
                "spin button" => get_value(&conn, bus, path).await.map(format_number),
                _ => None,
            }
        },
    );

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

async fn get_children(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
) -> Result<Vec<(String, OwnedObjectPath)>> {
    let reply = conn
        .call_method(
            Some(bus_name),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        )
        .await?;
    let children: Vec<(String, OwnedObjectPath)> = reply.body().deserialize()?;
    Ok(children)
}

/// Fetch the role via the numeric `GetRole` (AtspiRole enum) and map it to a canonical
/// libatspi-style name. Toolkits disagree on `GetRoleName` strings (GTK4 says `tab` and
/// `text box` where GTK3 says `page tab` and `text`), so the numeric ID is authoritative.
async fn get_role_name(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<String> {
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
fn role_name_from_id(id: u32) -> String {
    let name = match id {
        2 => "alert",
        7 => "check box",
        8 => "check menu item",
        11 => "combo box",
        16 => "dialog",
        19 => "file chooser",
        23 => "frame",
        28 => "internal frame",
        29 => "label",
        32 => "list item",
        33 => "menu",
        35 => "menu item",
        37 => "page tab",
        40 => "password text",
        43 => "push button",
        44 => "radio button",
        45 => "radio menu item",
        51 => "slider",
        52 => "spin button",
        61 => "text",
        55 => "table",
        56 => "table cell",
        57 => "table column header",
        58 => "table row header",
        62 => "toggle button",
        66 => "tree table",
        69 => "window",
        73 => "paragraph",
        75 => "application",
        78 => "embedded component",
        79 => "entry",
        81 => "caption",
        82 => "document frame",
        83 => "heading",
        85 => "section",
        88 => "link",
        90 => "table row",
        91 => "tree item",
        95 => "document web",
        116 => "static",
        130 => "switch",
        other => return format!("role#{other}"),
    };
    name.to_string()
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

/// First `limit` characters of the `Text` interface (`None` if the interface is missing).
async fn get_text_prefix(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    limit: i32,
) -> Option<String> {
    let count = get_char_count(conn, bus_name, path).await?;
    let end = clamp_text_end(count, limit);
    if end == 0 {
        return Some(String::new());
    }
    call_get_text(conn, bus_name, path, end).await
}

/// Whole `Text` content in one call (`end = -1`), cleaned of object-replacement characters.
async fn get_text_all(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<String> {
    let t = call_get_text(conn, bus_name, path, -1).await?;
    Some(strip_object_chars(&t))
}

/// Drop U+FFFC (embedded-object placeholders that Gecko leaves in container text).
fn strip_object_chars(s: &str) -> String {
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

/// Slider readout as a percentage of its range (`75%`), falling back to the raw value
/// when the range is unknown or degenerate (raw values like `49151` mean nothing to a model).
async fn get_slider_readout(conn: &zbus::Connection, bus_name: &str, path: &str) -> Option<String> {
    let (cur, min, max) = tokio::join!(
        get_value_prop(conn, bus_name, path, "CurrentValue"),
        get_value_prop(conn, bus_name, path, "MinimumValue"),
        get_value_prop(conn, bus_name, path, "MaximumValue"),
    );
    let cur = cur?;
    Some(match (min, max) {
        (Some(lo), Some(hi)) if hi > lo => format_percent(cur, lo, hi),
        _ => format_number(cur),
    })
}

fn format_percent(cur: f64, lo: f64, hi: f64) -> String {
    format!("{}%", (((cur - lo) / (hi - lo)) * 100.0).round() as i64)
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
    if v.fract() == 0.0 && v.abs() < 1e15 {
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
            | "page tab"
            | "list item"
            | "tree item"
            | "spin button"
            | "slider"
            | "switch"
            | "text"
            | "heading"
            | "table row"
            | "table cell"
            | "label"
            | "static"
            | "paragraph"
            | "section"
            | "caption"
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
        "label" | "static" | "paragraph" | "caption" | "heading" | "text"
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
        "document web" | "document frame" | "internal frame" | "embedded component"
    );
    let lenient = if lenient_showing {
        !is_content_container
    } else {
        is_content_container
    };
    !lenient && !has_state(states, STATE_SHOWING)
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
        let (bus, path) = (node.bus_name.clone(), node.path.clone());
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

fn is_on_screen(rect: Rect, window_rect: Option<Rect>) -> bool {
    if rect.width == 0 || rect.height == 0 {
        return false;
    }
    let rx1 = rect.x as i64;
    let ry1 = rect.y as i64;
    let rx2 = rx1 + rect.width as i64;
    let ry2 = ry1 + rect.height as i64;

    let Some(win) = window_rect else {
        return rx2 > 0 && ry2 > 0;
    };
    let wx1 = win.x as i64;
    let wy1 = win.y as i64;
    let wx2 = wx1 + win.width as i64;
    let wy2 = wy1 + win.height as i64;
    rx2 > wx1 && rx1 < wx2 && ry2 > wy1 && ry1 < wy2
}

fn truncate_clean(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn formats_slider_range_as_percent() {
        assert_eq!(format_percent(49151.0, 0.0, 65536.0), "75%");
        assert_eq!(format_percent(5.0, 0.0, 10.0), "50%");
    }

    #[test]
    fn maps_numeric_roles_to_canonical_names() {
        assert_eq!(role_name_from_id(37), "page tab"); // GTK4 GetRoleName says "tab"
        assert_eq!(role_name_from_id(61), "text"); // GTK4 GetRoleName says "text box"
        assert_eq!(role_name_from_id(43), "push button");
        assert_eq!(role_name_from_id(9999), "role#9999");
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
        assert!(is_actionable_role("table row", ""));
        assert!(is_actionable_role("table cell", ""));
        assert!(is_actionable_role("label", "Hi"));
        assert!(!is_actionable_role("label", "  "));
        assert!(!is_actionable_role("paragraph", ""));
        assert!(!is_actionable_role("section", ""));
        assert!(reads_text_as_name("paragraph") && !reads_text_as_name("section"));
    }

    #[test]
    fn prune_is_lenient_for_gecko_and_documents() {
        let vis = vec![1u32 << STATE_VISIBLE, 0];
        let both = vec![(1u32 << STATE_VISIBLE) | (1u32 << STATE_SHOWING), 0];
        let none = vec![0u32, 0];
        // GTK-style: VISIBLE without SHOWING is hidden (inactive notebook page).
        assert!(should_prune("push button", &vis, 5, false));
        assert!(!should_prune("push button", &both, 5, false));
        // Gecko: VISIBLE alone is enough, but invisible is still pruned.
        assert!(!should_prune("push button", &vis, 5, true));
        assert!(should_prune("push button", &none, 5, true));
        // Document containers are never dropped for lacking SHOWING.
        assert!(!should_prune("document web", &vis, 5, false));
        // Gecko: background tabs are VISIBLE but not SHOWING; the active tab is both.
        assert!(should_prune("document web", &vis, 5, true));
        assert!(should_prune("internal frame", &vis, 4, true));
        assert!(!should_prune("internal frame", &both, 4, true));
        // Shallow/container roots and failed state reads are never pruned.
        assert!(!should_prune("panel", &none, 1, false));
        assert!(!should_prune("frame", &none, 7, false));
        assert!(!should_prune("push button", &[], 7, false));
        assert!(toolkit_omits_showing("Gecko") && !toolkit_omits_showing("GTK"));
    }

    #[test]
    fn clamps_text_ranges_to_character_count() {
        assert_eq!(clamp_text_end(5, 41), 5); // short value: never ask past the end
        assert_eq!(clamp_text_end(100, 41), 41);
        assert_eq!(clamp_text_end(41, 41), 41);
        assert_eq!(clamp_text_end(0, 41), 0);
        assert_eq!(clamp_text_end(-3, 41), 0);
        assert_eq!(strip_object_chars("a\u{fffc} b\u{fffc}"), "a b");
    }

    #[test]
    fn checks_state_bits_and_truncation() {
        let states = vec![(1u32 << STATE_VISIBLE) | (1u32 << STATE_SHOWING), 0];
        assert!(has_state(&states, STATE_VISIBLE));
        assert!(has_state(&states, STATE_SHOWING));
        assert!(!has_state(&states, STATE_DEFUNCT));

        assert_eq!(truncate_clean("  Hello   world  ", 20), "Hello world");
        assert_eq!(truncate_clean("abcdefghij", 5), "abcd…");
    }

    #[test]
    fn state_bits_match_atspi_header() {
        assert_eq!(STATE_DEFUNCT, 6);
        assert_eq!(STATE_ENABLED, 8);
        assert_eq!(STATE_FOCUSED, 12);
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
        };
        assert_eq!(t.format(100), "name: Save\ntext: abcdefghij\nvalue: 5");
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
}
