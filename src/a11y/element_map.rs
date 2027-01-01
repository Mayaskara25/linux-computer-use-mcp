use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::types::Rect;

/// A single pruned, actionable UI element extracted from the live AT-SPI2 tree.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UiElement {
    /// Short handle for agent tool calls (`e1`, `e2`, ...). The MCP server re-assigns these from
    /// an [`IdRegistry`] so the same AT-SPI2 object keeps its ID across snapshots.
    pub id: String,
    /// D-Bus unique name of the owning application (identity key together with `path`).
    #[serde(skip)]
    pub bus: String,
    /// AT-SPI2 object path (identity key together with `bus`).
    #[serde(skip)]
    pub path: String,
    /// Normalized AT-SPI2 role name (e.g. `push button`, `entry`, `link`).
    pub role: String,
    /// Accessible label / text name (truncated to keep token usage compact).
    pub name: String,
    /// Screen-space bounding box in logical pixels.
    pub rect: Rect,
    /// Tree depth relative to the matched application/window root.
    pub depth: usize,
    /// Whether the element currently holds keyboard focus.
    pub focused: bool,
    /// Whether the element is enabled/sensitive.
    pub enabled: bool,
    /// Whether the element is checked (STATE_CHECKED).
    #[serde(skip)]
    pub checked: bool,
    /// `Some(true)` expanded, `Some(false)` collapsed, `None` not expandable.
    #[serde(skip)]
    pub expanded: Option<bool>,
    /// Current text (entries) or numeric value (sliders/spin buttons), truncated.
    #[serde(skip)]
    pub value: Option<String>,
    /// Index (into the map) of the nearest ancestor that is itself an element.
    #[serde(skip)]
    pub parent: Option<usize>,
    /// Index into the map's `modals` of the innermost enclosing modal dialog, if any.
    #[serde(skip)]
    pub modal: Option<usize>,
    /// A web-document element outside the visible area (kept only by name-target walks): act on
    /// it through AT-SPI; its rect is not a click target.
    #[serde(skip)]
    pub offscreen: bool,
    /// The untruncated name when `name` was cut for display: name targets match against it.
    #[serde(skip)]
    pub full_name: Option<String>,
    /// The longer text of a field whose `value` was cut for display (searches use it).
    #[serde(skip)]
    pub full_value: Option<String>,
}

impl UiElement {
    /// The name name-targets match: untruncated when available.
    pub fn match_name(&self) -> &str {
        self.full_name.as_deref().unwrap_or(&self.name)
    }

    /// The value searches match: longer than the displayed one when available.
    pub fn match_value(&self) -> Option<&str> {
        self.full_value.as_deref().or(self.value.as_deref())
    }
}

const EMPTY_NOTE: &str =
    "(no interactive AT-SPI2 elements found — use screenshot/SoM vision fallback)";

/// Short role label used by the compact format (`push button` -> `btn`).
pub fn role_abbrev(role: &str) -> &str {
    match role {
        "push button" | "button" | "push button menu" => "btn",
        "toggle button" => "tgl",
        "check box" => "chk",
        "radio button" => "rad",
        "menu item" | "check menu item" | "radio menu item" => "mi",
        "menu" => "menu",
        "link" => "lnk",
        "entry" => "in",
        "password text" => "pwd",
        "combo box" | "autocomplete" => "cmb",
        "page tab" => "tab",
        "list item" => "li",
        "tree item" => "ti",
        "spin button" => "spin",
        "slider" => "sld",
        "switch" => "sw",
        "text" | "label" | "static" | "section" | "caption" | "status bar" => "txt",
        "paragraph" => "p",
        "heading" => "h",
        "table row" => "row",
        "table cell" => "cell",
        VISUAL_TEXT => "ocr",
        VISUAL_ICON => "ico",
        other => other,
    }
}

fn quote_if_spaced(s: &str) -> String {
    let needs_quote = s
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\')
        || s.starts_with(['=', '*', '@', '!', '✓', '▾', '▸']);
    if needs_quote {
        format!("{s:?}")
    } else {
        s.to_string()
    }
}

/// Compact line without the leading ID: `btn Save`, `in "Search box" =hello *`, `chk Wrap ✓ !dis`.
/// Names are quoted only when they contain whitespace and omitted when empty; flags appear only
/// when non-default; `@x,y,wxh` only when `coords` is set.
pub fn compact_body(el: &UiElement, coords: bool) -> String {
    let mut out = String::with_capacity(32);
    out.push_str(role_abbrev(&el.role));
    if !el.name.is_empty() {
        out.push(' ');
        out.push_str(&quote_if_spaced(&el.name));
    }
    if let Some(v) = &el.value {
        out.push_str(" =");
        out.push_str(&quote_if_spaced(v));
    }
    if el.focused {
        out.push_str(" *");
    }
    if !el.enabled {
        out.push_str(" !dis");
    }
    if el.checked {
        out.push_str(" ✓");
    }
    match el.expanded {
        Some(true) => out.push_str(" ▾"),
        Some(false) => out.push_str(" ▸"),
        None => {}
    }
    if coords {
        let _ = write!(
            out,
            " @{},{},{}x{}",
            el.rect.x, el.rect.y, el.rect.width, el.rect.height
        );
    }
    out
}

/// Legacy verbose line without the `[id] ` prefix.
pub fn verbose_body(el: &UiElement) -> String {
    let mut out = el.role.clone();
    if !el.name.is_empty() {
        let _ = write!(out, " {:?}", el.name);
    }
    let _ = write!(
        out,
        " ({},{} {}x{})",
        el.rect.x, el.rect.y, el.rect.width, el.rect.height
    );
    if let Some(v) = &el.value {
        let _ = write!(out, " ={v:?}");
    }
    if el.focused {
        out.push_str(" *focused");
    }
    if !el.enabled {
        out.push_str(" [disabled]");
    }
    if el.checked {
        out.push_str(" [checked]");
    }
    match el.expanded {
        Some(true) => out.push_str(" [expanded]"),
        Some(false) => out.push_str(" [collapsed]"),
        None => {}
    }
    out
}

/// One printable element: `(id, body)` where `body` is the line without its ID.
pub type Line = (String, String);

/// Snapshot output mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapMode {
    Auto,
    Full,
    Diff,
}

impl SnapMode {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("full") => Self::Full,
            Some("diff") => Self::Diff,
            _ => Self::Auto,
        }
    }
}

fn format_line(id: &str, body: &str, verbose: bool) -> String {
    if verbose {
        format!("[{id}] {body}")
    } else {
        format!("{id} {body}")
    }
}

/// Exact UTF-8 byte length that [`format_lines`] would produce.
fn formatted_lines_len(lines: &[Line], verbose: bool) -> usize {
    if lines.is_empty() {
        return EMPTY_NOTE.len();
    }
    let overhead = if verbose { 4 } else { 2 };
    lines
        .iter()
        .map(|(id, body)| id.len() + body.len() + overhead)
        .sum()
}

/// Render lines as the full element list (one per line, trailing newline).
pub fn format_lines(lines: &[Line], verbose: bool) -> String {
    if lines.is_empty() {
        return EMPTY_NOTE.to_string();
    }
    let mut out = String::with_capacity(formatted_lines_len(lines, verbose));
    for (id, body) in lines {
        if verbose {
            out.push('[');
            out.push_str(id);
            out.push_str("] ");
        } else {
            out.push_str(id);
            out.push(' ');
        }
        out.push_str(body);
        out.push('\n');
    }
    out
}

/// Strip the trailing ` @x,y,wxh` suffix appended by `compact_body(..., coords: true)`.
fn strip_trailing_coords(body: &str) -> &str {
    if let Some((prefix, rest)) = body.rsplit_once(" @") {
        let mut parts = rest.split(',');
        if let (Some(x), Some(y), Some(wh), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let Some((w, h)) = wh.split_once('x')
            && x.parse::<i32>().is_ok()
            && y.parse::<i32>().is_ok()
            && w.parse::<u32>().is_ok()
            && h.parse::<u32>().is_ok()
        {
            return prefix;
        }
    }
    body
}

/// Compare two line bodies for diffing: when both carry coords (or neither does), require exact
/// equality so moved elements show up under `coords:true`; when only one side carries `@x,y,wxh`
/// (e.g. `desktop_snapshot(include_screenshot:true)` followed by `observe("diff")`), ignore the
/// coords toggle so unchanged elements aren't all reported as `~`.
fn diff_bodies_equal(old: &str, cur: &str) -> bool {
    if old == cur {
        return true;
    }
    let old_s = strip_trailing_coords(old);
    let cur_s = strip_trailing_coords(cur);
    (old_s.len() != old.len()) != (cur_s.len() != cur.len()) && old_s == cur_s
}

/// Diff of two printed views, keyed by ID: `+ e52 btn OK` (new), `- e17` (gone),
/// `~ e18 in Search =new text *` (name/flags/value changed; rect only when coords are in the body).
pub fn render_diff(prev: &[Line], cur: &[Line], verbose: bool) -> String {
    let prev_map: HashMap<&str, &str> =
        prev.iter().map(|(i, b)| (i.as_str(), b.as_str())).collect();
    let cur_ids: HashSet<&str> = cur.iter().map(|(i, _)| i.as_str()).collect();
    let mut body = String::new();
    let (mut added, mut changed, mut same) = (0usize, 0usize, 0usize);
    for (id, b) in cur {
        match prev_map.get(id.as_str()) {
            None => {
                added += 1;
                let _ = writeln!(body, "+ {}", format_line(id, b, verbose));
            }
            Some(old) if !diff_bodies_equal(old, b.as_str()) => {
                changed += 1;
                let _ = writeln!(body, "~ {}", format_line(id, b, verbose));
            }
            Some(_) => same += 1,
        }
    }
    let mut removed = 0usize;
    for (id, _) in prev {
        if !cur_ids.contains(id.as_str()) {
            removed += 1;
            let _ = writeln!(body, "- {id}");
        }
    }
    if added + removed + changed == 0 {
        return format!("Δ since last: no changes (={same} unchanged)\n");
    }
    format!("Δ since last: +{added} -{removed} ~{changed} (={same} unchanged)\n{body}")
}

/// Pick full vs diff output. `prev` is `None` on the first snapshot or after a window/view change.
/// `Auto` diffs only when the diff is shorter than the full list.
pub fn render_snapshot(
    mode: SnapMode,
    prev: Option<&[Line]>,
    cur: &[Line],
    verbose: bool,
) -> String {
    // On zero-AT-SPI2 windows (e.g. Swing canvases, games), both `prev` and `cur` are empty.
    // Avoid printing a misleading `Δ since last: no changes (=0 unchanged)` when pixels may have changed.
    if cur.is_empty() && prev.is_some_and(|p| p.is_empty()) {
        return "(no AT-SPI2 elements — use include_screenshot=true for visual state)\n"
            .to_string();
    }
    match (mode, prev) {
        (SnapMode::Full, _) | (_, None) => format_lines(cur, verbose),
        (SnapMode::Diff, Some(prev)) => render_diff(prev, cur, verbose),
        (SnapMode::Auto, Some(prev)) => {
            let diff = render_diff(prev, cur, verbose);
            if diff.len() < formatted_lines_len(cur, verbose) {
                diff
            } else {
                format_lines(cur, verbose)
            }
        }
    }
}

/// Longest name printed in a view filtered by name.
const FILTERED_NAME_MAX: usize = 200;

fn truncate_name(name: &str, max: usize) -> String {
    match name.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &name[..cut]),
        None => name.to_string(),
    }
}

/// What to print: scoping, filters and noise removal (all applied before diffing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewOpts {
    pub verbose: bool,
    pub coords: bool,
    /// Print the whole window even when a modal dialog is showing.
    pub scope_window: bool,
    /// Only descendants of this element ID.
    pub root: Option<String>,
    pub filter_role: Option<String>,
    pub filter_name: Option<String>,
    /// Drop `txt`/`h` elements.
    pub interactive_only: bool,
    /// Drop unnamed non-input elements and `txt`/`h` duplicating a neighbour's name.
    pub denoise: bool,
    /// Token budget for the printed lines (bytes/4); `0` = unlimited.
    pub max_tokens: usize,
}

impl Default for ViewOpts {
    fn default() -> Self {
        Self {
            verbose: false,
            coords: false,
            scope_window: false,
            root: None,
            filter_role: None,
            filter_name: None,
            interactive_only: false,
            denoise: true,
            max_tokens: DEFAULT_MAX_TOKENS,
        }
    }
}

/// The printable result of [`ElementMap::view`].
#[derive(Debug, Clone, Default)]
pub struct View {
    pub lines: Vec<Line>,
    /// e.g. `scoped to modal dialog "Save As"; pass scope:"window" for all`.
    pub scope_note: Option<String>,
    /// Elements dropped by the token budget.
    pub omitted: usize,
}

impl View {
    /// Element IDs included in this view, in document order.
    pub fn element_ids(&self) -> Vec<&str> {
        self.lines.iter().map(|(id, _)| id.as_str()).collect()
    }
}

/// Default token budget for a snapshot's element list.
pub const DEFAULT_MAX_TOKENS: usize = 1500;

/// Budget priority tier (lower = kept first): focused > inputs > buttons/toggles >
/// tabs/menus/headings > links/list items > text.
fn priority(el: &UiElement) -> u8 {
    if el.focused {
        return 0;
    }
    match role_abbrev(&el.role) {
        "in" | "pwd" | "cmb" => 1,
        "btn" | "tgl" | "chk" | "rad" | "sw" | "sld" | "spin" => 2,
        "tab" | "mi" | "menu" | "h" => 3,
        "lnk" | "li" | "ti" | "row" | "cell" => 4,
        _ => 5,
    }
}

/// Roles that stay useful without a name.
fn keeps_unnamed(role: &str) -> bool {
    matches!(
        role_abbrev(role),
        "in" | "pwd" | "cmb" | "sld" | "spin" | "chk" | "rad" | "sw" | "tgl" | "ico"
    )
}

/// Role of a text line read from the picture (`vision::labels`).
pub const VISUAL_TEXT: &str = "visual text";
/// Role of an icon-sized shape found in the picture.
pub const VISUAL_ICON: &str = "visual icon";

/// A label read from pixels: there is no accessibility object behind it.
pub fn is_visual_role(role: &str) -> bool {
    matches!(role, VISUAL_TEXT | VISUAL_ICON)
}

/// Static, text-bearing roles (dropped by `interactive_only`, lowest budget priority).
pub fn is_text_role(role: &str) -> bool {
    matches!(
        role,
        "text"
            | "heading"
            | "label"
            | "static"
            | "paragraph"
            | "section"
            | "caption"
            | "status bar"
    )
}

/// Roles that must not crowd out controls when the element cap is tight.
pub fn is_soft_role(role: &str) -> bool {
    is_text_role(role) || role == "table cell"
}

/// Container-like roles that take their name from the first named descendant when unnamed.
pub fn takes_derived_name(role: &str) -> bool {
    matches!(role, "table row" | "table cell" | "list item" | "tree item")
}

/// Maximum element-ancestor hops searched when deriving a container's name.
pub const NAME_DERIVE_HOPS: usize = 3;

/// True when `child_name` duplicates `parent_name` (exact match, or a boundary-aligned substring
/// of at least 3 characters so distinct short labels like `"0"` or `"2"` aren't falsely dropped).
fn is_redundant_text_name(parent_name: &str, child_name: &str) -> bool {
    if child_name.is_empty() || parent_name.is_empty() {
        return false;
    }
    if parent_name == child_name {
        return true;
    }
    if child_name.chars().count() < 3 {
        return false;
    }
    let mut start = 0;
    while let Some(rel_idx) = parent_name[start..].find(child_name) {
        let idx = start + rel_idx;
        let end = idx + child_name.len();
        let before_ok = parent_name[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = parent_name[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        let step = parent_name[idx..].chars().next().map_or(1, char::len_utf8);
        start = idx + step;
    }
    false
}

/// Post-walk clean-up of the raw element list, then renumber `e1..eN`:
/// 1. unnamed rows/cells/list items take the name of their nearest named text/cell descendant
///    (preferring leftmost `rect.x` among equal-hop descendants, at most [`NAME_DERIVE_HOPS`]
///    element levels down);
/// 2. text whose parent element's name already contains it is dropped (button + its label), as are
///    the cells of a row that carries its own name (or the same derived name);
/// 3. if a dropped redundant child held focus, `focused` is propagated to its nearest surviving
///    ancestor.
pub fn finalize(mut els: Vec<UiElement>) -> Vec<UiElement> {
    let n = els.len();
    let had_name: Vec<bool> = els.iter().map(|e| !e.name.is_empty()).collect();
    let mut best: Vec<Option<(usize, i32, usize)>> = vec![None; n];
    for j in 0..n {
        if els[j].name.is_empty() || !(is_text_role(&els[j].role) || els[j].role == "table cell") {
            continue;
        }
        let x = els[j].rect.x;
        let mut cur = els[j].parent;
        let mut hops = 0;
        while let Some(a) = cur {
            if hops >= NAME_DERIVE_HOPS {
                break;
            }
            if !had_name[a] && takes_derived_name(&els[a].role) {
                let replace = match best[a] {
                    None => true,
                    Some((best_hops, best_x, _)) => (hops, x) < (best_hops, best_x),
                };
                if replace {
                    best[a] = Some((hops, x, j));
                }
            }
            cur = els[a].parent;
            hops += 1;
        }
    }
    for (a, candidate) in best.into_iter().enumerate() {
        if let Some((_, _, src)) = candidate {
            els[a].name = els[src].name.clone();
        }
    }
    // A text element wrapping a control with the same name (`<label>Name <input></label>`).
    let mut wraps_same_named_control = vec![false; n];
    for e in &els {
        if let Some(p) = e.parent
            && !is_text_role(&e.role)
            && is_text_role(&els[p].role)
            && !e.name.is_empty()
            && els[p].name == e.name
        {
            wraps_same_named_control[p] = true;
        }
    }
    let keep: Vec<bool> = (0..n)
        .map(|i| {
            let e = &els[i];
            if wraps_same_named_control[i] {
                return false;
            }
            let Some(p) = e.parent else { return true };
            let parent = &els[p];
            let redundant_text =
                is_text_role(&e.role) && is_redundant_text_name(&parent.name, &e.name);
            let redundant_cell = e.role == "table cell"
                && parent.role == "table row"
                && (had_name[p] || (!e.name.is_empty() && parent.name == e.name));
            !(redundant_text || redundant_cell)
        })
        .collect();
    for (i, &kept) in keep.iter().enumerate() {
        if !kept && els[i].focused {
            let mut cur = els[i].parent;
            let mut hops = 0;
            while let Some(pi) = cur {
                if keep[pi] {
                    els[pi].focused = true;
                    break;
                }
                hops += 1;
                if hops > n {
                    break;
                }
                cur = els[pi].parent;
            }
        }
    }
    renumber(els, &keep)
}

fn renumber(els: Vec<UiElement>, keep: &[bool]) -> Vec<UiElement> {
    let mut new_idx: Vec<Option<usize>> = vec![None; els.len()];
    let mut next = 0;
    for (i, &k) in keep.iter().enumerate() {
        if k {
            new_idx[i] = Some(next);
            next += 1;
        }
    }
    let parents: Vec<Option<usize>> = els.iter().map(|e| e.parent).collect();
    let mut out = Vec::with_capacity(next);
    for (i, mut e) in els.into_iter().enumerate() {
        let Some(me) = new_idx[i] else { continue };
        // Nearest surviving ancestor.
        let mut p = parents[i];
        while let Some(pi) = p {
            if new_idx[pi].is_some() {
                break;
            }
            p = parents[pi];
        }
        e.parent = p.and_then(|pi| new_idx[pi]);
        e.id = format!("e{}", me + 1);
        out.push(e);
    }
    out
}

/// Assigns stable `e{n}` IDs keyed on `(bus, path)`: the same AT-SPI2 object keeps its ID across
/// snapshots. Reset when the target window changes or when it grows past [`IdRegistry::CAP`].
#[derive(Debug, Default, Clone)]
pub struct IdRegistry {
    ids: HashMap<String, HashMap<String, u32>>,
    count: usize,
    next: u32,
}

impl IdRegistry {
    pub const CAP: usize = 5000;

    pub fn reset(&mut self) {
        self.ids.clear();
        self.count = 0;
        self.next = 0;
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn contains(&self, bus: &str, path: &str) -> bool {
        self.ids.get(bus).is_some_and(|m| m.contains_key(path))
    }

    /// ID for `(bus, path)`, allocating a new one on first sight.
    pub fn id_for(&mut self, bus: &str, path: &str) -> String {
        if let Some(&n) = self.ids.get(bus).and_then(|m| m.get(path)) {
            return format!("e{n}");
        }
        self.next += 1;
        self.count += 1;
        let id = self.next;
        if let Some(paths) = self.ids.get_mut(bus) {
            paths.insert(path.to_string(), id);
        } else {
            let mut paths = HashMap::new();
            paths.insert(path.to_string(), id);
            self.ids.insert(bus.to_string(), paths);
        }
        format!("e{id}")
    }

    /// Re-ID every element of `map`, resetting first if inserting unseen keys would exceed
    /// [`Self::CAP`]. Returns `true` iff the registry hit `CAP` and reset IDs.
    pub fn assign(&mut self, map: &mut ElementMap) -> bool {
        let mut unseen = 0usize;
        let mut seen_new: HashSet<(&str, &str)> = HashSet::new();
        for el in map.elements() {
            if !self.contains(&el.bus, &el.path) && seen_new.insert((&el.bus, &el.path)) {
                unseen += 1;
            }
        }
        let did_reset = self.count + unseen > Self::CAP;
        if did_reset {
            self.reset();
        }
        map.reassign_ids(|el| self.id_for(&el.bus, &el.path));
        did_reset
    }
}

/// True if `role` (full AT-SPI2 name or its compact abbreviation, e.g. `push button`/`btn`)
/// matches `want`, which must already be ASCII-lowercase. Shared by snapshot `filter` and name targets.
pub fn role_matches(role: &str, want: &str) -> bool {
    let want = match want {
        "button" => "btn",
        "checkbox" => "chk",
        "radio" => "rad",
        "menuitem" => "mi",
        "textbox" | "input" | "textfield" => "in",
        "combobox" | "dropdown" => "cmb",
        "listitem" => "li",
        "treeitem" => "ti",
        "link" => "lnk",
        other => other,
    };
    // Pixels don't tell a button from a link, so a label read from them fits any role.
    role == VISUAL_TEXT || role_abbrev(role) == want || role.to_ascii_lowercase() == want
}

/// Case-insensitive name match against an ASCII-lowercase `want`: substring, or equality if `exact`.
pub fn name_matches(name: &str, want: &str, exact: bool) -> bool {
    let n = name.to_ascii_lowercase();
    if exact { n == want } else { n.contains(want) }
}

/// A by-name element query (`{"name","role","exact"}`), resolved against a fresh walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameQuery {
    pub name: String,
    pub role: Option<String>,
    pub exact: bool,
}

/// Ephemeral element cache mapping `e1..eN` to `UiElement` for O(1) action lookup.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ElementMap {
    elements: Vec<UiElement>,
    #[serde(skip)]
    index: HashMap<String, usize>,
    /// Names of modal dialogs found during the walk (`UiElement::modal` indexes into this).
    #[serde(skip)]
    modals: Vec<String>,
    /// Where the app's windows were when the positions were read.
    #[serde(skip)]
    read_at: Vec<(String, Rect)>,
}

impl ElementMap {
    pub fn from_elements(elements: Vec<UiElement>) -> Self {
        let mut index = HashMap::with_capacity(elements.len());
        for (i, el) in elements.iter().enumerate() {
            index.insert(el.id.clone(), i);
        }
        Self {
            elements,
            index,
            modals: Vec::new(),
            read_at: Vec::new(),
        }
    }

    /// Add labels read from the picture; IDs are assigned afterwards ([`IdRegistry::assign`]).
    pub fn with_labels(mut self, labels: Vec<UiElement>) -> Self {
        self.elements.extend(labels);
        self
    }

    pub fn with_modals(mut self, modals: Vec<String>) -> Self {
        self.modals = modals;
        self
    }

    pub fn set_read_at(&mut self, windows: Vec<(String, Rect)>) {
        self.read_at = windows;
    }

    pub fn read_at(&self) -> &[(String, Rect)] {
        &self.read_at
    }

    pub fn modals(&self) -> &[String] {
        &self.modals
    }

    /// Replace every element ID using `f` and rebuild the lookup index.
    pub fn reassign_ids(&mut self, mut f: impl FnMut(&UiElement) -> String) {
        for el in &mut self.elements {
            el.id = f(el);
        }
        self.index.clear();
        for (i, el) in self.elements.iter().enumerate() {
            self.index.insert(el.id.clone(), i);
        }
    }

    pub fn elements(&self) -> &[UiElement] {
        &self.elements
    }

    pub fn len(&self) -> usize {
        self.elements.len()
    }

    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&UiElement> {
        self.index.get(id).and_then(|&idx| self.elements.get(idx))
    }

    /// Innermost modal dialog index that has elements, unless `scope_window` disables scoping.
    pub(super) fn active_modal(&self, scope_window: bool) -> Option<usize> {
        if scope_window {
            return None;
        }
        (0..self.modals.len())
            .rev()
            .find(|&m| self.elements.iter().any(|e| e.modal == Some(m)))
    }

    /// Elements matching `q` in document order. An open modal dialog is searched first; only if it
    /// has no match is the whole window searched (popups such as combo lists are not tagged modal).
    /// Without a role, interactive matches win over plain text labels.
    pub fn find(&self, q: &NameQuery) -> Vec<&UiElement> {
        self.find_where(q, |_| true)
    }

    /// [`Self::find`] among the elements `keep` accepts.
    pub fn find_where(&self, q: &NameQuery, keep: impl Fn(&UiElement) -> bool) -> Vec<&UiElement> {
        let modal = self.active_modal(false);
        let hits = self.find_in(q, modal, &keep);
        if hits.is_empty() && modal.is_some() {
            return self.find_in(q, None, &keep);
        }
        hits
    }

    fn find_in(
        &self,
        q: &NameQuery,
        modal: Option<usize>,
        keep: &dyn Fn(&UiElement) -> bool,
    ) -> Vec<&UiElement> {
        let role = q.role.as_deref().map(str::to_ascii_lowercase);
        let name = q.name.to_ascii_lowercase();
        let mut hits: Vec<&UiElement> = self
            .elements
            .iter()
            .filter(|e| modal.is_none() || e.modal == modal)
            .filter(|e| role.as_deref().is_none_or(|r| role_matches(&e.role, r)))
            .filter(|e| name_matches(e.match_name(), &name, q.exact) && keep(e))
            .collect();
        if role.is_none() && hits.iter().any(|e| !is_text_role(&e.role)) {
            hits.retain(|e| !is_text_role(&e.role));
        }
        hits
    }

    /// Up to `limit` elements worth suggesting when `q` found nothing (modal scope first, then the
    /// whole window): same role or containing any word of the wanted name.
    pub fn near_candidates(&self, q: &NameQuery, limit: usize) -> Vec<String> {
        let modal = self.active_modal(false);
        let c = self.near_in(q, limit, modal);
        if c.is_empty() && modal.is_some() {
            return self.near_in(q, limit, None);
        }
        c
    }

    fn near_in(&self, q: &NameQuery, limit: usize, modal: Option<usize>) -> Vec<String> {
        let role = q.role.as_deref().map(str::to_ascii_lowercase);
        let words: Vec<String> = q
            .name
            .to_ascii_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        self.elements
            .iter()
            .filter(|e| modal.is_none() || e.modal == modal)
            .filter(|e| !e.name.is_empty())
            .filter(|e| {
                let n = e.name.to_ascii_lowercase();
                role.as_deref().is_some_and(|r| role_matches(&e.role, r))
                    || words.iter().any(|w| n.contains(w.as_str()))
            })
            .take(limit)
            .map(|e| format!("{} {:?}", role_abbrev(&e.role), e.name))
            .collect()
    }

    /// Apply scoping, filters and noise removal and return the lines to print.
    pub fn view(&self, opts: &ViewOpts) -> Result<View> {
        let mut scope_note = None;
        let mut idxs: Vec<usize> = (0..self.elements.len()).collect();

        if let Some(root) = &opts.root {
            let r = *self.index.get(root).ok_or_else(|| {
                anyhow!(
                    "Unknown element: unknown or stale root `{root}` (run `desktop_snapshot` first)"
                )
            })?;
            idxs.retain(|&i| self.is_descendant(i, r));
            scope_note = Some(format!("descendants of {root}"));
        } else if let Some(m) = self.active_modal(opts.scope_window) {
            idxs.retain(|&i| self.elements[i].modal == Some(m) || self.is_open_popup_item(i));
            scope_note = Some(format!(
                "scoped to modal dialog {:?}; pass scope:\"window\" for all",
                self.modals[m]
            ));
        }

        if opts.interactive_only {
            idxs.retain(|&i| !is_text_role(&self.elements[i].role));
        }
        if let Some(role) = opts.filter_role.as_deref().map(str::to_ascii_lowercase) {
            idxs.retain(|&i| role_matches(&self.elements[i].role, &role));
        }
        if let Some(name) = opts.filter_name.as_deref().map(str::to_ascii_lowercase) {
            // The whole text, not the part that fits a line: a confirmation code often sits past it.
            idxs.retain(|&i| {
                let e = &self.elements[i];
                name_matches(e.match_name(), &name, false)
                    || e.value
                        .as_deref()
                        .is_some_and(|v| name_matches(v, &name, false))
            });
        }
        if opts.denoise {
            idxs.retain(|&i| {
                let e = &self.elements[i];
                e.focused || !e.name.is_empty() || keeps_unnamed(&e.role)
            });
            let mut kept: Vec<usize> = Vec::with_capacity(idxs.len());
            for (pos, &i) in idxs.iter().enumerate() {
                let e = &self.elements[i];
                if !e.focused && is_text_role(&e.role) {
                    let dup_prev = kept
                        .last()
                        .is_some_and(|&p| self.elements[p].name == e.name);
                    let dup_next = idxs.get(pos + 1).is_some_and(|&n| {
                        !is_text_role(&self.elements[n].role) && self.elements[n].name == e.name
                    });
                    if dup_prev || dup_next {
                        continue;
                    }
                }
                kept.push(i);
            }
            idxs = kept;
        }

        let mut lines: Vec<(u8, Line)> = idxs
            .into_iter()
            .map(|i| {
                let el = &self.elements[i];
                // Someone who filters by text wants to read it.
                let whole;
                let el = match &el.full_name {
                    Some(full) if opts.filter_name.is_some() => {
                        whole = UiElement {
                            name: truncate_name(full, FILTERED_NAME_MAX),
                            ..el.clone()
                        };
                        &whole
                    }
                    _ => el,
                };
                let mut body = if opts.verbose {
                    verbose_body(el)
                } else {
                    compact_body(el, opts.coords)
                };
                if el.offscreen {
                    body.push_str(" (scrolled out)");
                }
                (priority(el), (el.id.clone(), body))
            })
            .collect();

        // Token budget: admit elements in priority order, then restore document order.
        let total = lines.len();
        if opts.max_tokens > 0 {
            let budget = opts.max_tokens * 4;
            let overhead = if opts.verbose { 4 } else { 2 };
            let mut order: Vec<usize> = (0..lines.len()).collect();
            order.sort_by_key(|&p| (lines[p].0, p));
            let mut keep = vec![false; lines.len()];
            let mut used = 0usize;
            for p in order {
                let (_, (id, body)) = &lines[p];
                let cost = id.len() + body.len() + overhead;
                if used + cost > budget && used > 0 {
                    break;
                }
                used += cost;
                keep[p] = true;
            }
            let mut it = keep.iter();
            lines.retain(|_| *it.next().unwrap_or(&true));
        }
        let omitted = total - lines.len();
        let lines = lines.into_iter().map(|(_, l)| l).collect();
        Ok(View {
            lines,
            scope_note,
            omitted,
        })
    }

    /// True if `root` is a strict ancestor of element `i` (via the nearest-element parent chain).
    /// A menu / menu item of an open dropdown (it hangs under a `menu` or a `combo box`), as
    /// opposed to a menu-bar entry. Popups are separate toplevels some toolkits do not tag as part
    /// of the modal dialog that opened them, yet they are what the user is interacting with.
    pub(super) fn is_open_popup_item(&self, i: usize) -> bool {
        let popup_role = |r: &str| {
            matches!(
                r,
                "menu" | "menu item" | "check menu item" | "radio menu item"
            )
        };
        if !popup_role(&self.elements[i].role) {
            return false;
        }
        let mut cur = self.elements[i].parent;
        let mut hops = 0;
        while let Some(p) = cur {
            if matches!(self.elements[p].role.as_str(), "menu" | "combo box") {
                return true;
            }
            hops += 1;
            if hops > self.elements.len() {
                break;
            }
            cur = self.elements[p].parent;
        }
        false
    }

    fn is_descendant(&self, i: usize, root: usize) -> bool {
        let mut cur = self.elements[i].parent;
        let mut hops = 0;
        while let Some(p) = cur {
            if p == root {
                return true;
            }
            hops += 1;
            if hops > self.elements.len() {
                break;
            }
            cur = self.elements[p].parent;
        }
        false
    }

    /// All elements as printable `(id, body)` lines.
    pub fn lines(&self, verbose: bool, coords: bool) -> Vec<Line> {
        self.elements
            .iter()
            .map(|el| {
                let body = if verbose {
                    verbose_body(el)
                } else {
                    compact_body(el, coords)
                };
                (el.id.clone(), body)
            })
            .collect()
    }

    /// Legacy verbose Playwright-style text representation (one line per element, with coordinates).
    pub fn to_verbose_text(&self) -> String {
        if self.elements.is_empty() {
            return EMPTY_NOTE.to_string();
        }
        let mut out = String::with_capacity(self.elements.len() * 64);
        for el in &self.elements {
            let _ = writeln!(out, "[{}] {}", el.id, verbose_body(el));
        }
        out
    }

    /// Render every element with the compact line format (see [`compact_body`]).
    pub fn to_compact_text(&self, coords: bool) -> String {
        if self.elements.is_empty() {
            return EMPTY_NOTE.to_string();
        }
        let mut out = String::with_capacity(self.elements.len() * 28);
        for el in &self.elements {
            let _ = writeln!(out, "{} {}", el.id, compact_body(el, coords));
        }
        out
    }

    /// Rough LLM token estimate (~4 UTF-8 bytes per token) for benchmark tracking.
    pub fn estimated_tokens(&self) -> usize {
        let text = self.to_verbose_text();
        text.len().div_ceil(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(role: &str, name: &str, parent: Option<usize>) -> UiElement {
        UiElement {
            role: role.into(),
            name: name.into(),
            parent,
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn finalize_derives_names_and_drops_redundant_children() {
        // Nautilus-like: named row with cells + labels, unnamed row named by a label child,
        // and a button whose label duplicates it.
        let els = vec![
            rel("table row", "a.txt. File", None), // 0
            rel("table cell", "a.txt", Some(0)),   // 1 dropped (named row)
            rel("label", "0 bytes", Some(0)),      // 2 kept
            rel("table row", "", None),            // 3 derives "b.txt"
            rel("table cell", "", Some(3)),        // 4 stays unnamed
            rel("label", "b.txt", Some(4)),        // 5 -> cell 4 gets name, row 3 (2 hops)
            rel("push button", "Save", None),      // 6
            rel("label", "Save", Some(6)),         // 7 dropped
            rel("list item", "", None),            // 8
            rel("a", "", Some(8)),                 // 9 (not text)
            rel("label", "deep", Some(9)),         // 10 named via 2 hops
        ];
        let out = finalize(els);
        let names: Vec<_> = out
            .iter()
            .map(|e| (e.id.as_str(), e.name.as_str()))
            .collect();
        assert_eq!(out.len(), 7);
        assert_eq!(out[0].name, "a.txt. File");
        assert!(
            !out.iter()
                .any(|e| e.role == "table cell" && e.name == "a.txt")
        );
        assert!(names.contains(&("e2", "0 bytes")));
        // Row 3 and cell 4 both took "b.txt"; cell 4 and the label under it are then redundant.
        let row = out
            .iter()
            .find(|e| e.role == "table row" && e.name == "b.txt");
        assert!(row.is_some());
        assert!(
            !out.iter()
                .any(|e| e.role == "table cell" && e.name == "b.txt")
        );
        assert!(!out.iter().any(|e| e.role == "label" && e.name == "b.txt"));
        assert!(!out.iter().any(|e| e.role == "label" && e.name == "Save"));
        assert_eq!(
            out.iter().find(|e| e.role == "list item").unwrap().name,
            "deep"
        );
        // IDs are renumbered contiguously and parents remapped.
        for (i, e) in out.iter().enumerate() {
            assert_eq!(e.id, format!("e{}", i + 1));
            assert!(e.parent.is_none_or(|p| p < i));
        }
    }

    #[test]
    fn finalize_drops_label_wrapping_same_named_control() {
        let els = vec![
            rel("label", "Name", None),
            rel("entry", "Name", Some(0)),
            rel("label", "Other", None),
            rel("entry", "Email", Some(2)),
        ];
        let out = finalize(els);
        let roles: Vec<_> = out
            .iter()
            .map(|e| (e.role.as_str(), e.name.as_str()))
            .collect();
        assert_eq!(
            roles,
            [("entry", "Name"), ("label", "Other"), ("entry", "Email")]
        );
        assert_eq!(out[0].parent, None);
        assert_eq!(out[2].parent, Some(1));
    }

    #[test]
    fn finalize_name_derivation_is_bounded_to_three_hops() {
        let els = vec![
            rel("list item", "", None),
            rel("x", "", Some(0)),
            rel("x", "", Some(1)),
            rel("x", "", Some(2)),
            rel("label", "too deep", Some(3)), // 4 hops from the list item
        ];
        let out = finalize(els);
        assert_eq!(out[0].name, "");
    }

    #[test]
    fn text_roles_get_txt_abbrev_lowest_priority_and_interactive_only_drops_them() {
        assert_eq!(role_abbrev("label"), "txt");
        assert_eq!(role_abbrev("static"), "txt");
        assert_eq!(role_abbrev("paragraph"), "p");
        assert_eq!(role_abbrev("table row"), "row");
        assert_eq!(role_abbrev("table cell"), "cell");
        let mut map = ElementMap::from_elements(vec![
            UiElement {
                id: "e1".into(),
                role: "paragraph".into(),
                name: "Hello world".into(),
                enabled: true,
                ..Default::default()
            },
            UiElement {
                id: "e2".into(),
                role: "table row".into(),
                name: "f.txt. File".into(),
                enabled: true,
                ..Default::default()
            },
        ]);
        let v = map.view(&ViewOpts::default()).unwrap();
        assert_eq!(v.lines.len(), 2);
        assert!(v.lines.iter().any(|(_, b)| b == "p \"Hello world\""));
        assert!(v.lines.iter().any(|(_, b)| b == "row \"f.txt. File\""));
        let v = map
            .view(&ViewOpts {
                interactive_only: true,
                ..ViewOpts::default()
            })
            .unwrap();
        assert_eq!(v.lines.len(), 1);
        assert!(priority(&map.elements[0]) > priority(&map.elements[1]));
        map.elements.clear();
    }

    #[test]
    fn element_map_lookup_and_compact_text() {
        let map = ElementMap::from_elements(vec![
            UiElement {
                id: "e1".into(),
                role: "push button".into(),
                name: "Submit".into(),
                rect: Rect::new(100, 200, 80, 32),
                depth: 2,
                focused: false,
                enabled: true,
                ..Default::default()
            },
            UiElement {
                id: "e2".into(),
                role: "entry".into(),
                name: "Search".into(),
                rect: Rect::new(20, 40, 300, 28),
                depth: 2,
                focused: true,
                enabled: true,
                ..Default::default()
            },
        ]);

        assert_eq!(map.len(), 2);
        assert_eq!(map.get("e2").unwrap().rect.center(), (170, 54));
        let text = map.to_verbose_text();
        assert!(text.contains("[e1] push button \"Submit\" (100,200 80x32)"));
        assert!(text.contains("[e2] entry \"Search\" (20,40 300x28) *focused"));
    }

    fn el(bus: &str, path: &str) -> UiElement {
        UiElement {
            bus: bus.into(),
            path: path.into(),
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn id_registry_is_stable_across_snapshots_and_resets() {
        let mut reg = IdRegistry::default();
        let mut a = ElementMap::from_elements(vec![el(":1.5", "/a"), el(":1.5", "/b")]);
        reg.assign(&mut a);
        assert_eq!(a.elements()[0].id, "e1");
        assert_eq!(a.elements()[1].id, "e2");
        // UI shifts: /a disappears, /c appears first. /b keeps e2, /c gets a fresh ID.
        let mut b = ElementMap::from_elements(vec![el(":1.5", "/c"), el(":1.5", "/b")]);
        reg.assign(&mut b);
        assert_eq!(b.get("e2").unwrap().path, "/b");
        assert_eq!(b.get("e3").unwrap().path, "/c");
        // Same path on another bus is a different object.
        assert_eq!(reg.id_for(":1.9", "/b"), "e4");
        reg.reset();
        assert!(reg.is_empty());
        assert_eq!(reg.id_for(":1.9", "/b"), "e1");
    }

    #[test]
    fn id_registry_resets_when_over_cap() {
        let mut reg = IdRegistry::default();
        for i in 0..IdRegistry::CAP {
            reg.id_for("b", &format!("/{i}"));
        }
        assert_eq!(reg.len(), IdRegistry::CAP);
        // Re-assigning already-known keys at CAP must NOT reset the registry.
        let mut known = ElementMap::from_elements(vec![el("b", "/0"), el("b", "/1")]);
        assert!(!reg.assign(&mut known));
        assert_eq!(reg.len(), IdRegistry::CAP);
        assert_eq!(known.elements()[0].id, "e1");
        assert_eq!(known.elements()[1].id, "e2");

        // One unseen key pushes past CAP -> resets and returns true.
        let mut m = ElementMap::from_elements(vec![el("b", "/new")]);
        assert!(reg.assign(&mut m));
        assert_eq!(reg.len(), 1);
        assert_eq!(m.elements()[0].id, "e1");
    }

    #[test]
    fn compact_format_flags_quoting_and_coords() {
        let btn = UiElement {
            id: "e17".into(),
            role: "push button".into(),
            name: "Save".into(),
            rect: Rect::new(1, 2, 30, 10),
            enabled: true,
            ..Default::default()
        };
        assert_eq!(compact_body(&btn, false), "btn Save");
        assert_eq!(compact_body(&btn, true), "btn Save @1,2,30x10");
        let inp = UiElement {
            role: "entry".into(),
            name: "Search box".into(),
            value: Some("hello".into()),
            focused: true,
            enabled: true,
            ..Default::default()
        };
        assert_eq!(compact_body(&inp, false), "in \"Search box\" =hello *");
        let chk = UiElement {
            role: "check box".into(),
            name: "Wrap".into(),
            checked: true,
            enabled: false,
            ..Default::default()
        };
        assert_eq!(compact_body(&chk, false), "chk Wrap !dis ✓");
        let tree = UiElement {
            role: "tree item".into(),
            name: "src".into(),
            expanded: Some(false),
            enabled: true,
            ..Default::default()
        };
        assert_eq!(compact_body(&tree, false), "ti src ▸");
        let anon = UiElement {
            role: "slider".into(),
            enabled: true,
            value: Some("5".into()),
            ..Default::default()
        };
        assert_eq!(compact_body(&anon, false), "sld =5");

        let map = ElementMap::from_elements(vec![btn]);
        let compact = map.to_compact_text(false);
        assert_eq!(compact, "e17 btn Save\n");
        assert!(compact.len() < map.to_verbose_text().len() / 2);
    }

    fn fx(id: &str, role: &str, name: &str) -> UiElement {
        UiElement {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn diff_reports_added_removed_changed() {
        let prev = ElementMap::from_elements(vec![
            fx("e1", "push button", "Save"),
            fx("e17", "push button", "Old"),
            UiElement {
                value: Some("a".into()),
                ..fx("e18", "entry", "Search")
            },
        ]);
        let cur = ElementMap::from_elements(vec![
            fx("e1", "push button", "Save"),
            UiElement {
                value: Some("new".into()),
                focused: true,
                ..fx("e18", "entry", "Search")
            },
            fx("e52", "push button", "OK"),
        ]);
        let p = prev.lines(false, false);
        let c = cur.lines(false, false);
        let d = render_diff(&p, &c, false);
        assert_eq!(
            d,
            "Δ since last: +1 -1 ~1 (=1 unchanged)\n~ e18 in Search =new *\n+ e52 btn OK\n- e17\n"
        );
        // Identical views -> no changes; a diff of 1 change is far shorter than the full view.
        assert_eq!(
            render_diff(&c, &c, false),
            "Δ since last: no changes (=3 unchanged)\n"
        );
        assert!(d.len() < format_lines(&c, false).len() + 40);
    }

    #[test]
    fn diff_ignores_rect_unless_coords_on() {
        let mut a = fx("e1", "push button", "Go");
        a.rect = Rect::new(0, 0, 10, 10);
        let mut b = a.clone();
        b.rect = Rect::new(5, 5, 10, 10);
        let (ma, mb) = (
            ElementMap::from_elements(vec![a]),
            ElementMap::from_elements(vec![b]),
        );
        assert!(
            render_diff(&ma.lines(false, false), &mb.lines(false, false), false)
                .contains("no changes")
        );
        assert!(
            render_diff(&ma.lines(false, true), &mb.lines(false, true), false)
                .contains("~ e1 btn Go @5,5,10x10")
        );
        // Toggling `coords` (e.g. include_screenshot=true followed by observe=diff) must NOT
        // report unchanged elements as modified.
        let with_coords = vec![
            ("e1".into(), "btn Backspace @10,20,34x34".into()),
            ("e2".into(), "in @10,60,200x30".into()),
        ];
        let without_coords = vec![
            ("e1".into(), "btn Backspace".into()),
            ("e2".into(), "in =7".into()),
        ];
        let d_toggle = render_diff(&with_coords, &without_coords, false);
        assert!(
            d_toggle.starts_with("Δ since last: +0 -0 ~1 (=1 unchanged)"),
            "{d_toggle}"
        );
        assert!(d_toggle.contains("~ e2 in =7") && !d_toggle.contains("Backspace"));
    }

    #[test]
    fn snapshot_modes_full_diff_and_auto_fallback() {
        let a = ElementMap::from_elements(
            (1..=20)
                .map(|i| fx(&format!("e{i}"), "push button", &format!("B{i}")))
                .collect(),
        );
        let mut b_els = a.elements().to_vec();
        b_els[3].name = "Changed".into();
        let b = ElementMap::from_elements(b_els);
        let (la, lb) = (a.lines(false, false), b.lines(false, false));
        // First snapshot (no prev) is always full, even for diff mode.
        let first = render_snapshot(SnapMode::Auto, None, &la, false);
        assert!(first.starts_with("e1 btn B1\n"));
        assert_eq!(render_snapshot(SnapMode::Diff, None, &la, false), first);
        // Auto picks the diff when it is smaller.
        let diff = render_snapshot(SnapMode::Auto, Some(&la), &lb, false);
        assert!(diff.starts_with("Δ since last: +0 -0 ~1 (=19 unchanged)\n~ e4 btn Changed"));
        assert!(diff.len() < format_lines(&lb, false).len() / 2);
        // Full mode ignores prev.
        assert_eq!(
            render_snapshot(SnapMode::Full, Some(&la), &lb, false),
            format_lines(&lb, false)
        );
        // Everything replaced: the diff is longer than the full output -> auto falls back to full,
        // explicit diff mode still returns the diff.
        let c = ElementMap::from_elements(vec![fx("e90", "push button", "X")]);
        let lc = c.lines(false, false);
        assert_eq!(
            render_snapshot(SnapMode::Auto, Some(&la), &lc, false),
            format_lines(&lc, false)
        );
        assert!(
            render_snapshot(SnapMode::Diff, Some(&la), &lc, false)
                .starts_with("Δ since last: +1 -20")
        );
    }

    fn with(mut e: UiElement, f: impl FnOnce(&mut UiElement)) -> UiElement {
        f(&mut e);
        e
    }

    #[test]
    fn verbose_body_keeps_value_and_state_flags() {
        let mut el = fx("e1", "check box", "Wrap");
        el.value = Some("Grace Hopper".into());
        el.checked = true;
        el.focused = true;
        el.enabled = false;
        el.expanded = Some(false);
        let v = verbose_body(&el);
        for want in [
            "=\"Grace Hopper\"",
            "*focused",
            "[disabled]",
            "[checked]",
            "[collapsed]",
        ] {
            assert!(v.contains(want), "{want} missing from {v}");
        }
        el.expanded = Some(true);
        assert!(verbose_body(&el).contains("[expanded]"));
        // A plain element stays terse.
        assert_eq!(
            verbose_body(&fx("e2", "push button", "OK")),
            "push button \"OK\" (0,0 0x0)"
        );
    }

    #[test]
    fn modal_view_includes_open_popup_items() {
        // A dialog (modal 0) with a combo whose popup is a separate toplevel (modal None), plus
        // the main window's menu bar entry, which stays out of the dialog's view.
        let els = vec![
            fx("e1", "menu item", "File"),
            with(fx("e2", "push button", "Save"), |e| e.modal = Some(0)),
            with(fx("e3", "combo box", "Type"), |e| e.modal = Some(0)),
            with(fx("e4", "menu", ""), |e| e.parent = Some(2)),
            with(fx("e5", "menu item", "One"), |e| e.parent = Some(3)),
            with(fx("e6", "menu item", "Two"), |e| e.parent = Some(2)),
        ];
        let map = ElementMap::from_elements(els).with_modals(vec!["Save As".into()]);
        let v = map
            .view(&ViewOpts {
                filter_role: Some("mi".into()),
                ..Default::default()
            })
            .unwrap();
        let text = format!("{:?}", v.lines);
        assert!(text.contains("One") && text.contains("Two"), "{text}");
        assert!(!text.contains("File"), "{text}");
        assert!(v.scope_note.is_some());
    }

    #[test]
    fn view_scopes_to_modal_and_root_and_filters() {
        let els = vec![
            fx("e1", "push button", "Open"),
            with(fx("e2", "push button", "Save"), |e| e.modal = Some(0)),
            with(fx("e3", "entry", "Name"), |e| e.modal = Some(0)),
            with(fx("e4", "tree item", "dir"), |e| e.expanded = Some(true)),
            with(fx("e5", "list item", "child"), |e| e.parent = Some(3)),
            with(fx("e6", "link", "grandchild"), |e| e.parent = Some(4)),
        ];
        let map = ElementMap::from_elements(els).with_modals(vec!["Save As".into()]);
        let v = map.view(&ViewOpts::default()).unwrap();
        assert_eq!(v.lines.len(), 2);
        assert_eq!(
            v.scope_note.as_deref(),
            Some("scoped to modal dialog \"Save As\"; pass scope:\"window\" for all")
        );
        let all = map
            .view(&ViewOpts {
                scope_window: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.lines.len(), 6);
        assert!(all.scope_note.is_none());
        // root: strict descendants through the parent chain (grandchildren included).
        let r = map
            .view(&ViewOpts {
                root: Some("e4".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            r.lines.iter().map(|l| l.0.as_str()).collect::<Vec<_>>(),
            ["e5", "e6"]
        );
        assert!(
            map.view(&ViewOpts {
                root: Some("e99".into()),
                ..Default::default()
            })
            .is_err()
        );
        // filters: role by abbreviation or full name, name by case-insensitive substring.
        let o = ViewOpts {
            scope_window: true,
            ..Default::default()
        };
        let f = map
            .view(&ViewOpts {
                filter_role: Some("btn".into()),
                ..o.clone()
            })
            .unwrap();
        assert_eq!(f.lines.len(), 2);
        let f = map
            .view(&ViewOpts {
                filter_role: Some("link".into()),
                filter_name: Some("GRAND".into()),
                ..o
            })
            .unwrap();
        assert_eq!(f.lines.len(), 1);
    }

    #[test]
    fn view_denoise_and_interactive_only() {
        let els = vec![
            fx("e1", "heading", "Settings"),
            fx("e2", "push button", "Settings"), // heading duplicates the next element's name
            fx("e3", "push button", ""),         // unnamed button: noise
            fx("e4", "entry", ""),               // unnamed entry: kept
            fx("e5", "text", "hello"),
            fx("e6", "text", "hello"), // duplicate of the previously kept text
            fx("e7", "text", "world"),
            fx("e8", "text", ""),
        ];
        let map = ElementMap::from_elements(els);
        let ids = |v: View| v.lines.into_iter().map(|l| l.0).collect::<Vec<_>>();
        assert_eq!(
            ids(map.view(&ViewOpts::default()).unwrap()),
            ["e2", "e4", "e5", "e7"]
        );
        let raw = map
            .view(&ViewOpts {
                denoise: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(raw.lines.len(), 8);
        let io = map
            .view(&ViewOpts {
                interactive_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ids(io), ["e2", "e4"]);
    }

    #[test]
    fn budget_keeps_priority_elements_in_document_order() {
        let mut els = Vec::new();
        for i in 0..30 {
            els.push(fx(
                &format!("e{}", i * 3 + 1),
                "text",
                &format!("label number {i}"),
            ));
            els.push(fx(&format!("e{}", i * 3 + 2), "link", &format!("link {i}")));
        }
        els.push(with(fx("e900", "entry", "Query"), |e| e.focused = true));
        els.push(fx("e901", "push button", "Go"));
        let map = ElementMap::from_elements(els);
        let full = map
            .view(&ViewOpts {
                max_tokens: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(full.lines.len(), 62);
        assert_eq!(full.omitted, 0);
        let v = map
            .view(&ViewOpts {
                max_tokens: 100,
                ..Default::default()
            })
            .unwrap();
        assert!(v.omitted > 0 && v.lines.len() + v.omitted == 62);
        let bytes: usize = format_lines(&v.lines, false).len();
        assert!(bytes <= 100 * 4 + 8, "{bytes}");
        let ids: Vec<&str> = v.lines.iter().map(|l| l.0.as_str()).collect();
        // Focused entry and button always survive; text is dropped before links; order is kept.
        assert!(ids.contains(&"e900") && ids.contains(&"e901"));
        assert!(v.lines.iter().all(|l| !l.1.starts_with("txt")));
        let pos = |id: &str| ids.iter().position(|x| *x == id).unwrap();
        assert!(pos("e2") < pos("e900") && pos("e900") < pos("e901"));
    }

    /// Deterministic ~150-element, GTK-ish window: toolbar, tabs, a list of files, a form.
    fn fixture_150() -> ElementMap {
        let mut els = Vec::new();
        let mut n = 0;
        let mut add = |role: &str, name: &str, x: i32, y: i32| {
            n += 1;
            els.push(UiElement {
                id: format!("e{n}"),
                role: role.into(),
                name: name.into(),
                rect: Rect::new(x, y, 96, 28),
                enabled: true,
                ..Default::default()
            });
        };
        for i in 0..12 {
            add("push button", &format!("Tool {i}"), 10 + i * 100, 40);
        }
        for i in 0..6 {
            add("page tab", &format!("document-{i}.rs"), 10 + i * 140, 80);
        }
        for i in 0..40 {
            add(
                "list item",
                &format!("src/module_{i}/mod.rs"),
                12,
                120 + i * 24,
            );
            add("text", &format!("src/module_{i}/mod.rs"), 40, 120 + i * 24);
        }
        for i in 0..20 {
            add(
                "link",
                &format!("Documentation link {i}"),
                400,
                120 + i * 20,
            );
        }
        for i in 0..10 {
            add("check box", &format!("Option {i}"), 700, 120 + i * 30);
            add(
                "text",
                &format!("Explains option {i} in detail"),
                740,
                120 + i * 30,
            );
        }
        for i in 0..6 {
            add("entry", &format!("Field {i}"), 700, 500 + i * 34);
        }
        for i in 0..6 {
            add("menu item", &format!("Menu action {i}"), 20, 700 + i * 24);
        }
        add("push button", "Save", 800, 900);
        add("push button", "Cancel", 900, 900);
        ElementMap::from_elements(els)
    }

    #[test]
    fn token_estimates_per_mode_for_150_element_fixture() {
        let map = fixture_150();
        assert!(map.len() >= 150, "{}", map.len());
        let tok = |s: &str| s.len().div_ceil(4);
        let verbose = map.to_verbose_text();
        let opts = ViewOpts::default();
        let compact_all = format_lines(
            &map.view(&ViewOpts {
                denoise: false,
                max_tokens: 0,
                ..opts.clone()
            })
            .unwrap()
            .lines,
            false,
        );
        let compact = map
            .view(&ViewOpts {
                max_tokens: 0,
                ..opts.clone()
            })
            .unwrap();
        let compact_text = format_lines(&compact.lines, false);
        let budget = map
            .view(&ViewOpts {
                max_tokens: 500,
                ..opts.clone()
            })
            .unwrap();
        let budget_text = format_lines(&budget.lines, false);

        // A diff after 3 changes: one rename, one new element, one removal.
        let mut els = map.elements().to_vec();
        els[0].name = "Renamed".into();
        els.remove(5);
        els.push(UiElement {
            id: "e500".into(),
            role: "push button".into(),
            name: "Undo".into(),
            enabled: true,
            ..Default::default()
        });
        let next = ElementMap::from_elements(els);
        let cur = next
            .view(&ViewOpts {
                max_tokens: 0,
                ..opts.clone()
            })
            .unwrap();
        let diff = render_snapshot(SnapMode::Auto, Some(&compact.lines), &cur.lines, false);

        println!("T10 token estimates (bytes/4), {} elements:", map.len());
        println!(
            "  old verbose          : {:>5} tok ({} bytes)",
            tok(&verbose),
            verbose.len()
        );
        println!("  compact (no denoise) : {:>5} tok", tok(&compact_all));
        println!(
            "  compact + denoise    : {:>5} tok ({} lines)",
            tok(&compact_text),
            compact.lines.len()
        );
        println!(
            "  compact + budget 500 : {:>5} tok ({} lines, {} omitted)",
            tok(&budget_text),
            budget.lines.len(),
            budget.omitted
        );
        println!("  diff after 3 changes : {:>5} tok", tok(&diff));

        assert!(tok(&compact_all) * 10 < tok(&verbose) * 6);
        assert!(tok(&compact_text) * 5 < tok(&verbose) * 2);
        assert!(tok(&compact_text) < tok(&compact_all)); // denoise drops duplicate text
        assert!(tok(&budget_text) <= 500 + 2 && budget.omitted > 0);
        assert!(tok(&diff) * 10 < tok(&compact_text));
        assert!(diff.starts_with("Δ since last: +1 -1 ~1"), "{diff}");
    }

    #[test]
    fn finalize_propagates_focus_leftmost_derivation_and_short_label_preservation() {
        // Focused redundant cell propagates focus to surviving row; leftmost equal-hop child wins;
        // short distinct labels ("0", "2") are not dropped by substring dedup against "file_2024".
        let mut row = rel("table row", "", None);
        row.rect = Rect::new(0, 10, 400, 24);
        let mut right_cell = rel("table cell", "12 KB", Some(0));
        right_cell.rect = Rect::new(300, 10, 80, 24);
        let mut left_cell = rel("table cell", "file_2024.txt", Some(0));
        left_cell.rect = Rect::new(20, 10, 180, 24);
        left_cell.focused = true;
        let mut short_zero = rel("label", "0", Some(0));
        short_zero.rect = Rect::new(220, 10, 20, 24);
        let mut short_two = rel("label", "2", Some(0));
        short_two.rect = Rect::new(240, 10, 20, 24);
        let mut empty_label = rel("label", "", Some(0));
        empty_label.rect = Rect::new(260, 10, 20, 24);
        let mut mid_word = rel("label", "202", Some(0)); // inside "2024" -> not on boundary
        mid_word.rect = Rect::new(280, 10, 30, 24);

        let out = finalize(vec![
            row,
            right_cell,
            left_cell,
            short_zero,
            short_two,
            empty_label,
            mid_word,
        ]);

        // Row derives leftmost equal-hop child ("file_2024.txt") and inherits focus from dropped cell.
        let surviving_row = out.iter().find(|e| e.role == "table row").unwrap();
        assert_eq!(surviving_row.name, "file_2024.txt");
        assert!(surviving_row.focused);
        // Duplicate left cell ("file_2024.txt") dropped, distinct right cell ("12 KB") kept.
        assert!(
            !out.iter()
                .any(|e| e.role == "table cell" && e.name == "file_2024.txt")
        );
        assert!(
            out.iter()
                .any(|e| e.role == "table cell" && e.name == "12 KB")
        );
        // Short distinct labels ("0", "2") and mid-word ("202") survive.
        assert!(out.iter().any(|e| e.role == "label" && e.name == "0"));
        assert!(out.iter().any(|e| e.role == "label" && e.name == "2"));
        assert!(out.iter().any(|e| e.role == "label" && e.name == "202"));
    }

    #[test]
    fn view_opts_eq_denoise_keeps_focused_heading_priority_and_element_ids() {
        assert_eq!(ViewOpts::default(), ViewOpts::default());
        assert_ne!(
            ViewOpts::default(),
            ViewOpts {
                verbose: true,
                ..Default::default()
            }
        );

        // Focused text duplicating neighbor name must NOT be dropped by denoise.
        let mut h = fx("e1", "heading", "Settings");
        h.focused = true;
        let btn = fx("e2", "push button", "Settings");
        let map = ElementMap::from_elements(vec![h, btn]);
        let v = map.view(&ViewOpts::default()).unwrap();
        assert_eq!(v.element_ids(), ["e1", "e2"]);

        // Headings sit at priority tier 3 (ahead of links/rows at tier 4 and text at tier 5).
        let heading = fx("e1", "heading", "Section");
        let link = fx("e2", "link", "Click");
        let text = fx("e3", "text", "Body");
        assert_eq!(priority(&heading), 3);
        assert!(priority(&heading) < priority(&link));
        assert!(priority(&link) < priority(&text));
    }

    #[test]
    fn quote_if_spaced_handles_special_chars_and_sigils() {
        assert_eq!(quote_if_spaced("Save"), "Save");
        assert_eq!(quote_if_spaced("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote_if_spaced("C:\\path"), "\"C:\\\\path\"");
        for sigil in ["=val", "*star", "@pos", "!dis", "✓ok", "▾open", "▸closed"] {
            let quoted = quote_if_spaced(sigil);
            assert!(
                quoted.starts_with('"') && quoted.ends_with('"'),
                "{sigil} -> {quoted}"
            );
        }
    }

    #[test]
    fn formatted_lines_len_matches_format_lines_exactly() {
        let lines = vec![
            ("e1".to_string(), "btn Save".to_string()),
            ("e12".to_string(), "in \"Search box\" =hi *".to_string()),
        ];
        assert_eq!(
            formatted_lines_len(&lines, false),
            format_lines(&lines, false).len()
        );
        assert_eq!(
            formatted_lines_len(&lines, true),
            format_lines(&lines, true).len()
        );
        assert_eq!(
            formatted_lines_len(&[], false),
            format_lines(&[], false).len()
        );
    }

    #[test]
    fn empty_to_empty_diff_warns_instead_of_no_changes() {
        let empty: Vec<Line> = Vec::new();
        for mode in [SnapMode::Diff, SnapMode::Auto] {
            let out = render_snapshot(mode, Some(&empty), &empty, false);
            assert!(out.contains("no AT-SPI2 elements"), "{out}");
            assert!(!out.contains("no changes"), "{out}");
        }
    }

    #[test]
    fn find_matches_role_abbrev_substring_exact_and_modal_scope() {
        let els = vec![
            fx("e1", "push button", "Save"),
            fx("e2", "label", "Save changes?"),
            fx("e3", "push button", "Save As"),
            with(fx("e4", "push button", "Save"), |e| e.modal = Some(0)),
            with(fx("e5", "check box", "Save backup"), |e| e.modal = Some(0)),
        ];
        let q = |name: &str, role: Option<&str>, exact: bool| NameQuery {
            name: name.into(),
            role: role.map(str::to_string),
            exact,
        };
        // A modal is showing: only its elements are searched.
        let map = ElementMap::from_elements(els.clone()).with_modals(vec!["Save As".into()]);
        let ids = |m: &ElementMap, q: &NameQuery| {
            m.find(q).iter().map(|e| e.id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(ids(&map, &q("save", Some("btn"), false)), ["e4"]);
        assert_eq!(ids(&map, &q("save", Some("chk"), false)), ["e5"]);
        assert_eq!(ids(&map, &q("save", Some("check box"), false)), ["e5"]);
        assert_eq!(ids(&map, &q("save", Some("checkbox"), false)), ["e5"]);
        assert_eq!(ids(&map, &q("save", Some("Button"), false)), ["e4"]);
        // Nothing matches inside the modal: fall back to the whole window (e.g. combo popups).
        assert_eq!(ids(&map, &q("Save As", Some("btn"), true)), ["e3"]);
        // No modal: whole window, document order, substring vs exact (case-insensitive).
        let m2 = ElementMap::from_elements(
            els.into_iter()
                .map(|mut e| {
                    e.modal = None;
                    e
                })
                .collect(),
        );
        assert_eq!(ids(&m2, &q("SAVE", Some("btn"), false)), ["e1", "e3", "e4"]);
        assert_eq!(ids(&m2, &q("save", Some("btn"), true)), ["e1", "e4"]);
        assert_eq!(ids(&m2, &q("Save As", Some("push button"), true)), ["e3"]);
        // No role: interactive matches win over the plain text label.
        assert_eq!(ids(&m2, &q("save", None, false)), ["e1", "e3", "e4", "e5"]);
        assert_eq!(ids(&m2, &q("changes", None, false)), ["e2"]);
        // Near candidates: same role or sharing a word.
        let c = m2.near_candidates(&q("Sav", Some("btn"), true), 8);
        assert_eq!(c.len(), 5);
        assert_eq!(m2.near_candidates(&q("Sav", Some("btn"), true), 2).len(), 2);
        assert!(c[0].starts_with("btn "));
    }
}
