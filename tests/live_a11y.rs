//! Live AT-SPI2 smoke test. Needs a running desktop session; run manually with
//! `cargo test --test live_a11y -- --ignored --nocapture`. Read-only (no input is sent).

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
}
