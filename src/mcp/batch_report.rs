//! The report of a long `desktop_batch` that went well: runs of plain steps become one line.

use std::fmt::Write as _;

use serde_json::Value;

use super::journal::REVIEW_HINT;

/// Always reported in full, so the agent sees where the batch ended.
const LAST_IN_FULL: usize = 3;

/// One executed step and where its lines are in the report.
pub(super) struct Step {
    pub number: usize,
    pub from: usize,
    pub to: usize,
    pub plain: bool,
}

/// Lines of a step's reply besides the first that the agent should see.
pub(super) fn notes<'a>(text: &'a str, content: &'a [Value]) -> impl Iterator<Item = &'a str> {
    let later = content
        .iter()
        .skip(1)
        .filter_map(|c| c.get("text").and_then(Value::as_str));
    text.lines()
        .skip(1)
        .chain(later.flat_map(str::lines))
        // `(settle:` is already reported for every batch.
        .filter(|l| !l.is_empty() && *l != REVIEW_HINT && !l.starts_with("(settle:"))
}

/// An input or wait with nothing to tell but that it happened.
pub(super) fn is_plain(tool: &str, content: &[Value]) -> bool {
    let text = content
        .first()
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let first = text.lines().next().unwrap_or("");
    (super::is_mutating_tool(tool) && tool != "desktop_window" || tool == "desktop_wait")
        && !first.contains(" [")
        && !first.contains("(auto:")
        && !text.contains("(settle:")
        && notes(text, content).next().is_none()
}

/// Replace each run of two or more plain steps, short of the last ones, with `3-9 ok`.
pub(super) fn group(report: &str, steps: &[Step]) -> String {
    let groupable = steps.len().saturating_sub(LAST_IN_FULL);
    let mut out = String::new();
    let mut i = 0;
    while i < steps.len() {
        let mut end = i;
        while end < groupable && steps[end].plain {
            end += 1;
        }
        if end >= i + 2 {
            let _ = writeln!(out, "{}-{} ok", steps[i].number, steps[end - 1].number);
            i = end;
        } else {
            out.push_str(&report[steps[i].from..steps[i].to]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(t: &str) -> Vec<Value> {
        vec![json!({ "type": "text", "text": t })]
    }

    #[test]
    fn groups_plain_runs_and_keeps_the_rest_and_the_last() {
        let mut report = String::new();
        let steps: Vec<Step> = (1..=10)
            .map(|n| {
                let from = report.len();
                let _ = writeln!(report, "{n}. line");
                Step {
                    number: n,
                    from,
                    to: report.len(),
                    plain: n != 4,
                }
            })
            .collect();
        assert_eq!(
            group(&report, &steps),
            "1-3 ok\n4. line\n5-7 ok\n8. line\n9. line\n10. line\n"
        );
    }

    #[test]
    fn reads_notes_and_warnings_are_not_plain() {
        assert!(is_plain("desktop_type", &text("Typed 3 ASCII chars")));
        assert!(is_plain(
            "desktop_press",
            &text(&format!("Activated `a`\n{REVIEW_HINT}"))
        ));
        assert!(!is_plain("desktop_get_text", &text("hello")));
        assert!(!is_plain("desktop_wait_for", &text("met")));
        assert!(!is_plain("desktop_window", &text("Window `a` is now at")));
        assert!(!is_plain(
            "desktop_press",
            &text("Activated `a` [target: matched 2]")
        ));
        let mut warned = text("Typed 3 ASCII chars");
        warned.push(json!({ "type": "text", "text": "warning: no focus" }));
        assert!(!is_plain("desktop_type", &warned));
        assert_eq!(
            notes("Typed 3 ASCII chars", &warned).collect::<Vec<_>>(),
            ["warning: no focus"]
        );
    }
}
