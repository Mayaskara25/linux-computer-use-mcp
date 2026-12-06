# Contributing to `linux-desktop-mcp`

Adding a new Linux compositor or window manager takes **~60 lines of Rust** — no changes to the MCP server, AT-SPI2 walker, or `/dev/uinput` input engine are needed.

## Add a Compositor Adapter in 3 Steps

1. **Copy an existing backend:** Start from `src/backends/wlroots.rs` (Sway) or `src/backends/hyprland.rs` (direct UNIX socket IPC).
2. **Implement the 4-method `CompositorBackend` trait** in `src/backends/mod.rs`:
   - `list_windows(&self) -> Result<Vec<WindowInfo>>`
   - `focus_window(&self, window_id: &str) -> Result<()>`
   - `capture_screen(&self, region: Option<Rect>) -> Result<RgbaImage>`
   - `desktop_bounds(&self) -> Result<Rect>` *(preserve `(min_x, min_y)` for multi-monitor layouts)*
3. **Register detection & test:** Wire your compositor into `detect_compositor()` / `detect_backend()` in `src/backends/mod.rs`, add unit tests for JSON/output parsing, and run:
   ```bash
   cargo test
   cargo build --release
   ./target/release/linux-desktop-mcp doctor
   ./target/release/linux-desktop-mcp bench --runs 5
   ```

## Good First Issues (Wanted Adapters)
- **Niri / River (`backends/niri.rs`):** Window enumeration + focus via `niri msg -j windows` / `niri msg action focus-window` + `grim`.
- **KDE KWin window control (`backends/kwin.rs`):** Extend `PortalBackend` with `kdotool` or KWin D-Bus scripting for `list_windows` and `focus_window`.
- **GNOME Shell window control:** Optional Window Calls D-Bus extension integration for `list_windows` / `focus_window`.
- **Native Wayland Screencopy:** Direct `zwlr_screencopy_manager_v1` capture into a reused `shm` buffer (cuts 1080p capture from ~58 ms to ~5–10 ms).
- **NixOS Flake & Home Manager module:** Package `linux-desktop-mcp` with optional udev rule + `input` group module.
