//! Text search over a snapshot that was already taken (`desktop_snapshot` with `query`).
//!
//! An element matches when every word of the query occurs in its own name or value, or when the
//! words are spread over its row (nearest table row, list item or tree item) and it holds one the
//! row's name lacks: "order 118 open" finds the "Open" button in the row "Order 118". With a role
//! filter it needs none itself: "order 118" + `btn` finds that row's buttons.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::a11y::element_map::{
    ElementMap, UiElement, compact_body, is_text_role, is_visual_role, role_matches, verbose_body,
};
use crate::types::Rect;

/// Hits listed unless the caller sets its own token budget.
pub const DEFAULT_MAX_HITS: usize = 20;
/// Longest name printed for a hit; longer texts are cut around the match.
const EXCERPT_CHARS: usize = 160;
const VALUE_EXCERPT_CHARS: usize = 80;
/// Text kept in front of the match in an excerpt.
const EXCERPT_LEAD: usize = 40;
const MAX_CLOSEST: usize = 5;

#[derive(Debug, Clone, Default)]
pub struct SearchOpts {
    pub query: String,
    pub role: Option<String>,
    /// Must also occur in the element's own text (`filter.name`).
    pub name: Option<String>,
    /// Only descendants of this element ID.
    pub root: Option<String>,
    pub interactive_only: bool,
    pub coords: bool,
    pub verbose: bool,
    /// `0` = no limit.
    pub max_hits: usize,
    /// Token budget (bytes/4); `0` = no limit.
    pub max_tokens: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Found {
    pub total: usize,
    pub shown: usize,
    /// Hits grouped under their heading and row, one line each.
    pub text: String,
    /// Name of the open dialog, when a listed hit lies behind it.
    pub behind_dialog: Option<String>,
    /// When nothing matched: elements holding some of the words.
    pub closest: Vec<String>,
}

/// The words of a query, lowercase.
pub fn words(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in query.split_whitespace().map(str::to_lowercase) {
        if !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

fn is_row(role: &str) -> bool {
    matches!(role, "table row" | "list item" | "tree item")
}

struct Search<'a> {
    map: &'a ElementMap,
    els: &'a [UiElement],
    words: Vec<String>,
    /// Searchable text of each element, lowercase; empty for anything inside a password field.
    own: Vec<String>,
    /// Nearest row of each element (itself, for a row).
    row: Vec<Option<usize>>,
    row_text: HashMap<usize, String>,
}

impl<'a> Search<'a> {
    fn new(map: &'a ElementMap, words: Vec<String>) -> Self {
        let els = map.elements();
        let secret = |e: &UiElement| e.role == "password text";
        let mut own = Vec::with_capacity(els.len());
        let mut row = Vec::with_capacity(els.len());
        let mut row_text: HashMap<usize, String> = HashMap::new();
        for (i, e) in els.iter().enumerate() {
            let text = if ancestors(els, i).any(|a| secret(&els[a])) {
                String::new()
            } else {
                let mut t = e.match_name().to_lowercase();
                if let Some(v) = e.match_value().filter(|_| !secret(e)) {
                    t.push('\n');
                    t.push_str(&v.to_lowercase());
                }
                t
            };
            let r = std::iter::once(i)
                .chain(ancestors(els, i))
                .find(|&a| is_row(&els[a].role));
            if let Some(r) = r {
                let t = row_text.entry(r).or_default();
                t.push_str(&text);
                t.push('\n');
            }
            own.push(text);
            row.push(r);
        }
        Self {
            map,
            els,
            words,
            own,
            row,
            row_text,
        }
    }

    fn has_all(&self, text: &str) -> bool {
        self.words.iter().all(|w| text.contains(w.as_str()))
    }

    fn words_in(&self, i: usize) -> usize {
        self.words
            .iter()
            .filter(|w| self.own[i].contains(w.as_str()))
            .count()
    }

    /// Whether `i` holds a word that the name of its row lacks (any word, if it lacks none).
    fn adds_a_word(&self, i: usize, row: usize) -> bool {
        let named = self.has_all(&self.own[row]);
        self.words.iter().any(|w| {
            self.own[i].contains(w.as_str()) && (named || !self.own[row].contains(w.as_str()))
        })
    }

    fn matches(&self, i: usize, by_role: bool) -> bool {
        if self.has_all(&self.own[i]) {
            return true;
        }
        self.row[i].is_some_and(|r| {
            self.has_all(&self.row_text[&r]) && (by_role || (r != i && self.adds_a_word(i, r)))
        })
    }

    fn hits(&self, opts: &SearchOpts, root: Option<usize>) -> Vec<usize> {
        let role = opts.role.as_deref().map(str::to_ascii_lowercase);
        let name = opts.name.as_deref().map(str::to_lowercase);
        let is_hit: Vec<bool> = (0..self.els.len())
            .map(|i| {
                let e = &self.els[i];
                root.is_none_or(|r| ancestors(self.els, i).any(|a| a == r))
                    && !(opts.interactive_only && is_text_role(&e.role))
                    && role.as_deref().is_none_or(|r| role_matches(&e.role, r))
                    && name.as_deref().is_none_or(|n| self.own[i].contains(n))
                    && self.matches(i, role.is_some())
            })
            .collect();
        // A label next to the control it names says nothing the control doesn't.
        let named_by_neighbour = |i: usize| {
            is_text_role(&self.els[i].role)
                && [i.checked_sub(1), Some(i + 1)]
                    .into_iter()
                    .flatten()
                    .any(|n| {
                        is_hit.get(n) == Some(&true)
                            && !is_text_role(&self.els[n].role)
                            && self.els[n].match_name() == self.els[i].match_name()
                    })
        };
        // Nor does a table cell that is named after the button or link in it.
        let mut wraps_hit = vec![false; self.els.len()];
        for i in (0..self.els.len()).filter(|&i| is_hit[i]) {
            for a in ancestors(self.els, i) {
                wraps_hit[a] |= self.els[a].role == "table cell"
                    && self.els[a].match_name() == self.els[i].match_name();
            }
        }
        tree_order(self.els)
            .into_iter()
            .filter(|&i| is_hit[i] && !wraps_hit[i] && !named_by_neighbour(i))
            .collect()
    }

    /// The row a hit sits in, else its nearest named ancestor that isn't just named after it.
    fn container(&self, i: usize) -> Option<usize> {
        let named = |a: &usize| {
            let n = &self.els[*a].name;
            !n.is_empty() && *n != self.els[i].name
        };
        if let Some(r) = self.row[i].filter(|&r| r != i && !self.els[r].name.is_empty()) {
            return Some(r);
        }
        ancestors(self.els, i).find(named)
    }

    /// The closest heading above a hit in its column. Without positions: the last one before it on
    /// the same tree level (walks are breadth-first, so list order says nothing across levels).
    fn heading(&self, i: usize) -> Option<usize> {
        let e = &self.els[i];
        if e.role == "heading" {
            return None;
        }
        let headings = (0..self.els.len()).filter(|&h| {
            let c = &self.els[h];
            c.role == "heading" && !c.name.is_empty() && c.modal == e.modal
        });
        // A row is as wide as its table: its last button is under the same heading as its first.
        let row = self.row[i].map(|r| self.els[r].rect);
        let rect = row.filter(|r| r.is_non_empty()).unwrap_or(e.rect);
        if !rect.is_non_empty() {
            return headings
                .filter(|&h| h < i && self.els[h].depth == e.depth)
                .max();
        }
        let right = |r: Rect| i64::from(r.x) + i64::from(r.width);
        let mid = i64::from(rect.center().1);
        headings
            .filter(|&h| {
                let c = &self.els[h];
                c.rect.is_non_empty()
                    && i64::from(c.rect.y) + i64::from(c.rect.height) <= mid
                    && i64::from(c.rect.x) < right(rect)
                    && i64::from(rect.x) < right(c.rect)
            })
            .max_by_key(|&h| self.els[h].rect.y)
    }

    fn line(&self, i: usize, opts: &SearchOpts, excerpts: bool, behind: bool) -> String {
        let e = &self.els[i];
        let mut shown = e.clone();
        if e.role == "password text" {
            shown.value = None;
        }
        if excerpts {
            shown.name = excerpt(e.match_name(), &self.words, EXCERPT_CHARS);
            shown.value = shown
                .value
                .and(e.match_value())
                .map(|v| excerpt(v, &self.words, VALUE_EXCERPT_CHARS));
        }
        let mut s = if opts.verbose {
            format!("[{}] {}", e.id, verbose_body(&shown))
        } else {
            // Labels read from pixels may have no name: their place tells them apart.
            let coords = opts.coords || is_visual_role(&e.role);
            format!("{} {}", e.id, compact_body(&shown, coords))
        };
        if e.offscreen {
            s.push_str(" (scrolled out)");
        }
        if behind {
            s.push_str(" (behind the dialog)");
        }
        s
    }

    fn closest(&self) -> Vec<String> {
        let mut scored: Vec<(usize, usize)> = (0..self.els.len())
            .map(|i| (self.words_in(i), i))
            .filter(|(n, _)| *n > 0)
            .collect();
        scored.sort_by_key(|&(n, i)| (std::cmp::Reverse(n), i));
        let mut seen = HashSet::new();
        scored
            .into_iter()
            .filter(|&(_, i)| seen.insert(self.els[i].match_name()))
            .take(MAX_CLOSEST)
            .map(|(_, i)| self.line(i, &SearchOpts::default(), true, false))
            .collect()
    }
}

/// Strict ancestors of `i`, nearest first.
fn ancestors(els: &[UiElement], i: usize) -> impl Iterator<Item = usize> + '_ {
    std::iter::successors(els[i].parent, |&p| els[p].parent).take(els.len())
}

/// Element indexes with every element right after its parent (walks list them breadth-first).
fn tree_order(els: &[UiElement]) -> Vec<usize> {
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); els.len()];
    let mut stack = Vec::new();
    for (i, e) in els.iter().enumerate().rev() {
        match e.parent {
            Some(p) => children[p].push(i),
            None => stack.push(i),
        }
    }
    let mut out = Vec::with_capacity(els.len());
    while let Some(i) = stack.pop() {
        out.push(i);
        stack.append(&mut children[i]);
    }
    out
}

/// At most `max` characters of `text`, from the part that holds the most query words.
fn excerpt(text: &str, words: &[String], max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let lower: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    // (start, end, word) of every occurrence.
    let mut found: Vec<(usize, usize, usize)> = Vec::new();
    for (w, word) in words.iter().enumerate() {
        let word: Vec<char> = word.chars().collect();
        for (at, part) in lower.windows(word.len()).enumerate() {
            if part == word {
                found.push((at, at + word.len(), w));
            }
        }
    }
    found.sort_unstable();
    let start_for = |at: usize| at.saturating_sub(EXCERPT_LEAD).min(chars.len() - max);
    let mut best = (0, 0);
    for &(at, ..) in &found {
        let start = start_for(at);
        let inside: HashSet<usize> = found
            .iter()
            .filter(|(s, e, _)| *s >= start && *e <= start + max)
            .map(|f| f.2)
            .collect();
        if inside.len() > best.0 {
            best = (inside.len(), start);
        }
    }
    let (start, end) = (best.1, best.1 + max);
    let cut: String = chars[start..end].iter().collect();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        cut.trim(),
        if end < chars.len() { "…" } else { "" }
    )
}

/// Hits under one heading, by container (`None`: listed directly).
type Section = (Option<usize>, Vec<(Option<usize>, Vec<usize>)>);

/// Search the whole window, also behind an open dialog. `None`: `opts.root` is not in the map.
pub fn search(map: &ElementMap, opts: &SearchOpts) -> Option<Found> {
    let els = map.elements();
    let root = match &opts.root {
        Some(id) => Some(els.iter().position(|e| e.id == *id)?),
        None => None,
    };
    let s = Search::new(map, words(&opts.query));
    if s.words.is_empty() {
        return Some(Found::default());
    }
    let hits = s.hits(opts, root);
    if hits.is_empty() {
        return Some(Found {
            closest: s.closest(),
            ..Found::default()
        });
    }

    let front = s.map.active_modal(false);
    let behind =
        |i: usize| front.is_some() && els[i].modal != front && !s.map.is_open_popup_item(i);
    let budget = match opts.max_tokens {
        0 => usize::MAX,
        t => t * 4,
    };
    let max_hits = match opts.max_hits {
        0 => usize::MAX,
        n => n,
    };
    let mut listed: Vec<usize> = Vec::new();
    let mut headers: HashSet<usize> = HashSet::new();
    let mut used = 0usize;
    for &i in hits.iter().take(max_hits) {
        let new_headers: Vec<usize> = [s.heading(i), s.container(i)]
            .into_iter()
            .flatten()
            .filter(|h| !headers.contains(h))
            .collect();
        let cost = |i: usize, hit: bool| s.line(i, opts, hit, behind(i)).len() + 4;
        used += cost(i, true) + new_headers.iter().map(|&h| cost(h, false)).sum::<usize>();
        if used > budget && !listed.is_empty() {
            break;
        }
        headers.extend(new_headers);
        listed.push(i);
    }

    // Hits without a heading go first, so they don't read as part of a section.
    let mut sections: Vec<Section> = vec![(None, Vec::new())];
    for &i in &listed {
        let is_heading = els[i].role == "heading";
        let heading = if is_heading { Some(i) } else { s.heading(i) };
        let at = sections
            .iter()
            .position(|(h, _)| *h == heading)
            .unwrap_or_else(|| {
                sections.push((heading, Vec::new()));
                sections.len() - 1
            });
        if is_heading {
            continue;
        }
        // A hit that holds other hits is printed once, as their header.
        let own_header = is_row(&els[i].role) || headers.contains(&i);
        let container = if own_header { Some(i) } else { s.container(i) };
        let groups = &mut sections[at].1;
        let g = groups
            .iter()
            .position(|(c, _)| *c == container)
            .unwrap_or_else(|| {
                groups.push((container, Vec::new()));
                groups.len() - 1
            });
        if !own_header {
            groups[g].1.push(i);
        }
    }

    let is_listed: HashSet<usize> = listed.iter().copied().collect();
    let line = |i: usize| s.line(i, opts, is_listed.contains(&i), behind(i));
    let mut text = String::new();
    for (heading, groups) in &sections {
        if let Some(h) = heading {
            let _ = writeln!(
                text,
                "{}{}",
                line(*h),
                if groups.is_empty() { "" } else { ":" }
            );
        }
        for (container, items) in groups {
            if let Some(c) = container {
                let _ = writeln!(
                    text,
                    "{}{}",
                    line(*c),
                    if items.is_empty() { "" } else { ":" }
                );
            }
            for &i in items {
                let indent = if container.is_some() { "  " } else { "" };
                let _ = writeln!(text, "{indent}{}", line(i));
            }
        }
    }
    Some(Found {
        total: hits.len(),
        shown: listed.len(),
        text,
        behind_dialog: front
            .filter(|_| listed.iter().any(|&i| behind(i)))
            .map(|m| map.modals()[m].clone()),
        closest: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(n: usize, role: &str, name: &str, parent: Option<usize>) -> UiElement {
        UiElement {
            id: format!("e{n}"),
            path: format!("/{n}"),
            role: role.into(),
            name: name.into(),
            enabled: true,
            parent,
            ..Default::default()
        }
    }

    fn at(mut e: UiElement, x: i32, y: i32) -> UiElement {
        e.rect = Rect::new(x, y, 100, 20);
        e
    }

    fn q(query: &str) -> SearchOpts {
        SearchOpts {
            query: query.into(),
            max_hits: DEFAULT_MAX_HITS,
            max_tokens: 1500,
            ..Default::default()
        }
    }

    fn run(map: &ElementMap, opts: &SearchOpts) -> Found {
        search(map, opts).unwrap()
    }

    /// Listed breadth-first, as walks do: rows first, then what is in them.
    fn orders() -> ElementMap {
        ElementMap::from_elements(vec![
            at(el(1, "heading", "March", None), 0, 0),
            at(el(2, "table row", "Order 118", None), 0, 40),
            at(el(3, "table row", "Order 119", None), 0, 80),
            at(el(4, "heading", "April", None), 0, 120),
            at(el(5, "table row", "Order 120", None), 0, 160),
            at(el(6, "table cell", "Shipped", Some(1)), 100, 40),
            at(el(7, "push button", "Open", Some(1)), 200, 40),
            at(el(8, "check box", "", Some(1)), 300, 40),
            at(el(9, "table cell", "Waiting", Some(2)), 100, 80),
            at(el(10, "push button", "Open", Some(2)), 200, 80),
            at(el(11, "push button", "Open", Some(4)), 0, 160),
        ])
    }

    #[test]
    fn words_match_one_element_in_any_order_and_case() {
        let map = ElementMap::from_elements(vec![
            el(1, "link", "Grüße aus Köln", None),
            el(2, "link", "Köln", None),
        ]);
        let f = run(&map, &q("KÖLN  grüße"));
        assert_eq!(
            (f.total, f.text.as_str()),
            (1, "e1 lnk \"Grüße aus Köln\"\n")
        );
        assert_eq!(run(&map, &q("köl")).total, 2);
    }

    #[test]
    fn words_may_be_spread_over_a_row_but_not_over_rows() {
        let map = orders();
        let f = run(&map, &q("order 118 open"));
        assert_eq!(f.total, 1, "{}", f.text);
        assert_eq!(
            f.text,
            "e1 h March:\ne2 row \"Order 118\":\n  e7 btn Open\n"
        );
        assert_eq!(run(&map, &q("shipped 119")).total, 0);
    }

    #[test]
    fn a_cell_named_after_its_button_is_left_out() {
        let map = ElementMap::from_elements(vec![
            el(1, "table row", "Order 118", None),
            el(2, "table cell", "Open", Some(0)),
            el(3, "push button", "Open", Some(1)),
        ]);
        let f = run(&map, &q("order 118 open"));
        assert_eq!(f.total, 1, "{}", f.text);
        assert!(f.text.contains("e3 btn Open"), "{}", f.text);
    }

    #[test]
    fn a_role_finds_that_kind_of_element_in_the_matching_row() {
        let map = orders();
        let mut o = q("order 118");
        o.role = Some("chk".into());
        let f = run(&map, &o);
        assert_eq!(f.total, 1);
        assert!(f.text.contains("  e8 chk\n"), "{}", f.text);
        // The row itself, although its text is in its cells.
        o = q("118 shipped");
        o.role = Some("row".into());
        assert!(run(&map, &o).text.contains("e2 row \"Order 118\"\n"));
    }

    #[test]
    fn hits_are_grouped_in_document_order_without_repeating_context() {
        let f = run(&orders(), &q("open"));
        assert_eq!(
            f.text,
            "e1 h March:\ne2 row \"Order 118\":\n  e7 btn Open\ne3 row \"Order 119\":\n  e10 btn Open\n\
             e4 h April:\ne5 row \"Order 120\":\n  e11 btn Open\n"
        );
        // Rows and headings that match are printed once.
        let f = run(&orders(), &q("order"));
        assert_eq!(f.total, 3);
        assert_eq!(f.text.matches("e2 ").count(), 1);
        assert_eq!(run(&orders(), &q("march")).text, "e1 h March\n");
    }

    #[test]
    fn a_heading_of_another_column_is_not_context() {
        let map = ElementMap::from_elements(vec![
            at(el(1, "heading", "Results", None), 300, 0),
            at(el(2, "heading", "Filters", None), 0, 20),
            at(el(3, "link", "Lamp", None), 320, 60),
        ]);
        assert_eq!(run(&map, &q("lamp")).text, "e1 h Results:\ne3 lnk Lamp\n");
    }

    #[test]
    fn root_role_and_interactive_only_narrow_a_search() {
        let map = orders();
        let mut o = q("open");
        o.root = Some("e3".into());
        assert_eq!(run(&map, &o).total, 1);
        o.root = Some("e99".into());
        assert!(search(&map, &o).is_none());
        let mut o = q("march");
        o.interactive_only = true;
        assert_eq!(run(&map, &o).total, 0);
    }

    #[test]
    fn long_texts_are_cut_around_the_match() {
        let long = format!(
            "{} Confirmation code K7Q-410 {}",
            "lorem ".repeat(80),
            "x ".repeat(300)
        );
        let mut p = el(1, "paragraph", "lorem lorem…", None);
        p.full_name = Some(long.clone());
        let mut field = el(2, "entry", "Notes", None);
        field.value = Some("lorem lorem…".into());
        field.full_value = Some(long);
        let f = run(&ElementMap::from_elements(vec![p, field]), &q("k7q-410"));
        assert_eq!(f.total, 2);
        assert_eq!(f.text.matches("code K7Q-410").count(), 2, "{}", f.text);
        assert!(f.text.contains("\"…") && f.text.len() < 400, "{}", f.text);
        // The part with the most words wins over the first word alone.
        let text = format!("red {} red shoes", "a ".repeat(200));
        assert!(excerpt(&text, &words("red shoes"), 60).ends_with("red shoes"));
    }

    #[test]
    fn hits_are_capped_by_count_and_by_tokens() {
        let map = ElementMap::from_elements(
            (1..=50)
                .map(|n| el(n, "link", &format!("Item {n}"), None))
                .collect(),
        );
        let f = run(&map, &q("item"));
        assert_eq!((f.total, f.shown, f.text.lines().count()), (50, 20, 20));
        assert!(f.text.starts_with("e1 ") && f.text.contains("e20 "));
        let mut o = q("item");
        (o.max_hits, o.max_tokens) = (0, 25);
        let f = run(&map, &o);
        assert!(
            f.shown < 10 && f.shown > 1 && f.text.len() <= 100,
            "{}",
            f.text
        );
    }

    #[test]
    fn no_hit_names_the_elements_with_most_of_the_words() {
        let f = run(&orders(), &q("order 118 refund"));
        assert_eq!(f.total, 0);
        assert_eq!(f.closest[0], "e2 row \"Order 118\"");
        assert!(f.closest.len() <= MAX_CLOSEST);
    }

    #[test]
    fn passwords_are_neither_matched_nor_shown() {
        let mut pw = el(1, "password text", "Password", None);
        pw.value = Some("hunter2".into());
        pw.full_value = Some("hunter2".into());
        // Some toolkits put the typed text in a child.
        let inner = el(2, "static", "hunter2", Some(0));
        let li = el(3, "list item", "Login", None);
        let mut in_row = pw.clone();
        in_row.id = "e4".into();
        in_row.parent = Some(2);
        let map = ElementMap::from_elements(vec![pw, inner, li, in_row]);
        for query in ["hunter2", "password hunter2", "login hunter"] {
            let f = run(&map, &q(query));
            assert_eq!(f.total, 0, "{query}: {}", f.text);
            assert!(!f.closest.join(" ").contains("hunter2"));
        }
        let mut o = q("login hunter2");
        o.role = Some("pwd".into());
        assert_eq!(run(&map, &o).total, 0);
        let f = run(&map, &q("password"));
        assert!(f.total == 2 && !f.text.contains("hunter2"), "{}", f.text);
    }

    #[test]
    fn hits_behind_an_open_dialog_are_marked() {
        let mut inside = el(2, "push button", "Save", None);
        inside.modal = Some(0);
        let map = ElementMap::from_elements(vec![el(1, "push button", "Save all", None), inside])
            .with_modals(vec!["Save As".into()]);
        let f = run(&map, &q("save"));
        assert_eq!(f.behind_dialog.as_deref(), Some("Save As"));
        assert_eq!(
            f.text,
            "e1 btn \"Save all\" (behind the dialog)\ne2 btn Save\n"
        );
        let mut o = q("save");
        o.root = Some("e1".into());
        assert_eq!(run(&map, &o).behind_dialog, None);
    }
}
