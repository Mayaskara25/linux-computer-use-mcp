# Contributing to `linux-desktop-mcp`

Adding a new Linux compositor or window manager takes **~60 lines of Rust** — no changes to the MCP server, AT-SPI2 walker, or `/dev/uinput` input engine are needed.

## Add a Compositor Adapter in 3 Steps

1. **Copy an existing backend:** Start from `src/backends/wlroots.rs` (Sway) or `src/backends/hyprland.rs` (direct UNIX socket IPC).
2. **Implement the `CompositorBackend` trait** from `src/backends/mod.rs`. Required (the other methods have defaults):
   - `name(&self) -> &'static str`
   - `list_windows(&self) -> Result<Vec<WindowInfo>>`
   - `focus_window(&self, window_id: &str) -> Result<()>`
   - `capture_screen(&self, region: Option<Rect>) -> Result<RgbImage>`
   - `desktop_bounds(&self) -> Result<Rect>` *(preserve `(min_x, min_y)` for multi-monitor layouts)*
3. **Register detection & test:** Wire your compositor into `detect_compositor()` / `detect_backend()` in `src/backends/mod.rs`, add unit tests for JSON/output parsing, and run:
   ```bash
   cargo test
   cargo build --release
   ./target/release/linux-desktop-mcp doctor
   ./target/release/linux-desktop-mcp bench --runs 5
   ```

## Good First Issues

- **Test on Sway or X11:** both backends are written but need reports from real desktops. No Rust needed.
- **Niri (`src/backends/niri.rs`):** window list and focus through `niri msg`, screenshots with `grim`.

Bigger pieces where help is wanted:

- **GNOME canvas and approval card:** GNOME has no layer-shell, so the Shell extension (`extension/gnome`) has to draw them, as it does the border. Reports from GNOME 45-50 are welcome too: only 51 is tested.
- **Native Wayland screencopy:** capture with `zwlr_screencopy_manager_v1` into a reused `shm` buffer instead of `grim`.
- **NixOS flake and Home Manager module:** package the binary with an optional `uaccess` udev rule.
