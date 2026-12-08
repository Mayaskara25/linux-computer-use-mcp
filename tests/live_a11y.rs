//! Live AT-SPI2 smoke test. Needs a running desktop session; run manually with
//! `cargo test --test live_a11y -- --ignored --nocapture`. Read-only (no input is sent).

use std::collections::HashSet;

use linux_desktop_mcp::a11y::element_map::{DEFAULT_MAX_TOKENS, ViewOpts, format_lines};
use linux_desktop_mcp::a11y::{A11yClient, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ELEMENTS};
use linux_desktop_mcp::backends::detect_backend;

#[tokio::test]
#[ignore = "requires a live desktop session with AT-SPI2"]
async fn snapshots_focused_window_without_error() {
    let backend = detect_backend().expect("compositor backend");
    let windows = backend.list_windows().await.expect("list windows");
    let focused = windows.iter().find(|w| w.focused);

    let client = A11yClient::connect().await.expect("connect to AT-SPI2");
    let snap = client
        .snapshot_window(focused, DEFAULT_MAX_ELEMENTS, DEFAULT_MAX_DEPTH)
        .await
        .expect("snapshot focused window");

    println!(
        "app={:?} visited={} elements={}",
        snap.matched_app,
        snap.visited_nodes,
        snap.elements.len()
    );

    assert!(
        snap.elements.len() <= DEFAULT_MAX_ELEMENTS,
        "element count {} exceeded cap {}",
        snap.elements.len(),
        DEFAULT_MAX_ELEMENTS
    );

    let mut seen_ids = HashSet::with_capacity(snap.elements.len());
    for el in snap.elements.elements() {
        assert!(
            seen_ids.insert(el.id.as_str()),
            "duplicate element id `{}`",
            el.id
        );
        assert_eq!(
            snap.elements.get(&el.id),
            Some(el),
            "ElementMap::get({:?}) round-trip mismatch",
            el.id
        );
        assert!(
            el.rect.is_non_empty(),
            "element {} ({} {:?}) has empty rect {:?}",
            el.id,
            el.role,
            el.name,
            el.rect
        );
    }

    let opts = ViewOpts::default();
    let view = snap.elements.view(&opts).expect("build default view");
    assert_eq!(view.element_ids().len(), view.lines.len());
    if view.lines.len() > 1 {
        let rendered = format_lines(&view.lines, opts.verbose);
        let budget_bytes = DEFAULT_MAX_TOKENS * 4;
        assert!(
            rendered.len() <= budget_bytes,
            "rendered view {} bytes exceeded budget {} bytes",
            rendered.len(),
            budget_bytes
        );
    }
}
