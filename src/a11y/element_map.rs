use std::collections::HashMap;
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
}

const EMPTY_NOTE: &str =
    "(no interactive AT-SPI2 elements found — use screenshot/SoM vision fallback)";

/// Short role label used by the compact format (`push button` -> `btn`).
pub fn role_abbrev(role: &str) -> &str {
    match role {
        "push button" | "button" => "btn",
        "toggle button" => "tgl",
        "check box" => "chk",
        "radio button" => "rad",
        "menu item" | "check menu item" | "radio menu item" => "mi",
        "menu" => "menu",
        "link" => "lnk",
        "entry" => "in",
        "password text" => "pwd",
        "combo box" => "cmb",
        "page tab" => "tab",
        "list item" => "li",
        "tree item" => "ti",
        "spin button" => "spin",
        "slider" => "sld",
        "switch" => "sw",
        "text" | "label" | "static" | "section" | "caption" => "txt",
        "paragraph" => "p",
        "heading" => "h",
        "table row" => "row",
        "table cell" => "cell",
        other => other,
    }
}

fn quote_if_spaced(s: &str) -> String {
    if s.chars().any(char::is_whitespace) {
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
    if el.focused {
        out.push_str(" *focused");
    }
    if !el.enabled {
        out.push_str(" [disabled]");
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

/// Render lines as the full element list (one per line, trailing newline).
pub fn format_lines(lines: &[Line], verbose: bool) -> String {
    if lines.is_empty() {
        return EMPTY_NOTE.to_string();
    }
    let mut out = String::with_capacity(lines.len() * 28);
    for (id, body) in lines {
        out.push_str(&format_line(id, body, verbose));
        out.push('\n');
    }
    out
}

/// Diff of two printed views, keyed by ID: `+ e52 btn OK` (new), `- e17` (gone),
/// `~ e18 in Search =new text *` (name/flags/value changed; rect only when coords are in the body).
pub fn render_diff(prev: &[Line], cur: &[Line], verbose: bool) -> String {
    let prev_map: HashMap<&str, &str> =
        prev.iter().map(|(i, b)| (i.as_str(), b.as_str())).collect();
    let cur_ids: std::collections::HashSet<&str> = cur.iter().map(|(i, _)| i.as_str()).collect();
    let mut body = String::new();
    let (mut added, mut changed, mut same) = (0usize, 0usize, 0usize);
    for (id, b) in cur {
        match prev_map.get(id.as_str()) {
            None => {
                added += 1;
                let _ = writeln!(body, "+ {}", format_line(id, b, verbose));
            }
            Some(old) if *old != b.as_str() => {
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
    let full = format_lines(cur, verbose);
    match (mode, prev) {
        (SnapMode::Full, _) | (_, None) => full,
        (m, Some(prev)) => {
            let diff = render_diff(prev, cur, verbose);
            if m == SnapMode::Diff || diff.len() < full.len() {
                diff
            } else {
                full
            }
        }
    }
}

/// What to print: scoping, filters and noise removal (all applied before diffing).
#[derive(Debug, Clone)]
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

/// Default token budget for a snapshot's element list.
pub const DEFAULT_MAX_TOKENS: usize = 1500;

/// Budget priority tier (lower = kept first): focused > inputs > buttons/toggles > tabs/menus >
/// links/list items > text.
fn priority(el: &UiElement) -> u8 {
    if el.focused {
        return 0;
    }
    match role_abbrev(&el.role) {
        "in" | "pwd" | "cmb" => 1,
        "btn" | "tgl" | "chk" | "rad" | "sw" | "sld" | "spin" => 2,
        "tab" | "mi" | "menu" => 3,
        "lnk" | "li" | "ti" | "row" | "cell" => 4,
        _ => 5,
    }
}

/// Roles that stay useful without a name.
fn keeps_unnamed(role: &str) -> bool {
    matches!(
        role_abbrev(role),
        "in" | "pwd" | "cmb" | "sld" | "spin" | "chk" | "rad" | "sw" | "tgl"
    )
}

/// Static, text-bearing roles (dropped by `interactive_only`, lowest budget priority).
pub fn is_text_role(role: &str) -> bool {
    matches!(
        role,
        "text" | "heading" | "label" | "static" | "paragraph" | "section" | "caption"
    )
}

/// Roles that must not crowd out controls when the element cap is tight.
pub fn is_soft_role(role: &str) -> bool {
    is_text_role(role) || role == "table cell"
}

/// Container-like roles that take their name from the first named descendant when unnamed.
fn takes_derived_name(role: &str) -> bool {
    matches!(role, "table row" | "table cell" | "list item" | "tree item")
}

/// Maximum element-ancestor hops searched when deriving a container's name.
const NAME_DERIVE_HOPS: usize = 3;

/// Post-walk clean-up of the raw element list, then renumber `e1..eN`:
/// 1. unnamed rows/cells/list items take the name of their first named text/cell descendant
///    (at most [`NAME_DERIVE_HOPS`] element levels down);
/// 2. text whose parent element's name already contains it is dropped (button + its label), as are
///    the cells of a row that carries its own name (`file.txt. File` row vs its cells).
pub fn finalize(mut els: Vec<UiElement>) -> Vec<UiElement> {
    let n = els.len();
    let had_name: Vec<bool> = els.iter().map(|e| !e.name.is_empty()).collect();
    for j in 0..n {
        if els[j].name.is_empty() || !(is_text_role(&els[j].role) || els[j].role == "table cell") {
            continue;
        }
        let name = els[j].name.clone();
        let mut cur = els[j].parent;
        let mut hops = 0;
        while let Some(a) = cur {
            if hops >= NAME_DERIVE_HOPS {
                break;
            }
            if els[a].name.is_empty() && takes_derived_name(&els[a].role) {
                els[a].name = name.clone();
            }
            cur = els[a].parent;
            hops += 1;
        }
    }
    // A text element wrapping a control with the same name (`<label>Name <input></label>`).
    let mut wraps_same_named_control = vec![false; n];
    for e in &els {
        if let Some(p) = e.parent
            && !is_text_role(&e.role)
            && is_text_role(&els[p].role)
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
                is_text_role(&e.role) && !parent.name.is_empty() && parent.name.contains(&e.name);
            let redundant_cell =
                e.role == "table cell" && parent.role == "table row" && had_name[p];
            !(redundant_text || redundant_cell)
        })
        .collect();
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
#[derive(Debug, Default)]
pub struct IdRegistry {
    ids: HashMap<(String, String), u32>,
    next: u32,
}

impl IdRegistry {
    pub const CAP: usize = 5000;

    pub fn reset(&mut self) {
        self.ids.clear();
        self.next = 0;
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// ID for `(bus, path)`, allocating a new one on first sight.
    pub fn id_for(&mut self, bus: &str, path: &str) -> String {
        if let Some(n) = self.ids.get(&(bus.to_string(), path.to_string())) {
            return format!("e{n}");
        }
        self.next += 1;
        self.ids
            .insert((bus.to_string(), path.to_string()), self.next);
        format!("e{}", self.next)
    }

    /// Re-ID every element of `map` (resetting first if the registry would exceed its cap).
    pub fn assign(&mut self, map: &mut ElementMap) {
        if self.ids.len() + map.len() > Self::CAP {
            self.reset();
        }
        map.reassign_ids(|el| self.id_for(&el.bus, &el.path));
    }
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
        }
    }

    pub fn with_modals(mut self, modals: Vec<String>) -> Self {
        self.modals = modals;
        self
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

    /// Apply scoping, filters and noise removal and return the lines to print.
    pub fn view(&self, opts: &ViewOpts) -> Result<View> {
        let mut scope_note = None;
        let mut idxs: Vec<usize> = (0..self.elements.len()).collect();

        if let Some(root) = &opts.root {
            let r = *self.index.get(root).ok_or_else(|| {
                anyhow!("Unknown or stale root `{root}` (run `desktop_snapshot` first)")
            })?;
            idxs.retain(|&i| self.is_descendant(i, r));
            scope_note = Some(format!("descendants of {root}"));
        } else if !opts.scope_window
            && let Some(m) = (0..self.modals.len())
                .rev()
                .find(|&m| self.elements.iter().any(|e| e.modal == Some(m)))
        {
            idxs.retain(|&i| self.elements[i].modal == Some(m));
            scope_note = Some(format!(
                "scoped to modal dialog {:?}; pass scope:\"window\" for all",
                self.modals[m]
            ));
        }

        if opts.interactive_only {
            idxs.retain(|&i| !is_text_role(&self.elements[i].role));
        }
        if let Some(role) = opts.filter_role.as_deref().map(str::to_ascii_lowercase) {
            idxs.retain(|&i| {
                let r = &self.elements[i].role;
                role_abbrev(r) == role || r.to_ascii_lowercase() == role
            });
        }
        if let Some(name) = opts.filter_name.as_deref().map(str::to_ascii_lowercase) {
            idxs.retain(|&i| self.elements[i].name.to_ascii_lowercase().contains(&name));
        }
        if opts.denoise {
            idxs.retain(|&i| {
                let e = &self.elements[i];
                e.focused || !e.name.is_empty() || keeps_unnamed(&e.role)
            });
            let mut kept: Vec<usize> = Vec::with_capacity(idxs.len());
            for (pos, &i) in idxs.iter().enumerate() {
                let e = &self.elements[i];
                if is_text_role(&e.role) {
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
                let body = if opts.verbose {
                    verbose_body(el)
                } else {
                    compact_body(el, opts.coords)
                };
                (priority(el), (el.id.clone(), body))
            })
            .collect();

        // Token budget: admit elements in priority order, then restore document order.
        let total = lines.len();
        if opts.max_tokens > 0 {
            let budget = opts.max_tokens * 4;
            let mut order: Vec<usize> = (0..lines.len()).collect();
            order.sort_by_key(|&p| (lines[p].0, p));
            let mut keep = vec![false; lines.len()];
            let mut used = 0usize;
            for p in order {
                let (_, (id, body)) = &lines[p];
                let cost = id.len() + body.len() + 3;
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
        assert_eq!(out.len(), 8);
        assert_eq!(out[0].name, "a.txt. File");
        assert!(
            !out.iter()
                .any(|e| e.role == "table cell" && e.name == "a.txt")
        );
        assert!(names.contains(&("e2", "0 bytes")));
        // Row 3 and cell 4 both took "b.txt"; the label under cell 4 is then redundant.
        let row = out
            .iter()
            .find(|e| e.role == "table row" && e.name == "b.txt");
        assert!(row.is_some());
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
        let mut m = ElementMap::from_elements(vec![el("b", "/new")]);
        reg.assign(&mut m);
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
}
