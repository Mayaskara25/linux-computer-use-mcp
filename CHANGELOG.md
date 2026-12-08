# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.2.0] - Unreleased

### Added
- Name targets: `target {name, role, nth, exact, timeout_ms}` accepted wherever `element_id` is (press,
  double_click, long_press, scroll, get_text, `from_target`/`to_target` for drag, and inside `desktop_batch`),
  resolved from a fresh scoped walk so a batch can span a dialog opening. Misses retry, then list candidates.
- `desktop_wait_for` (read-only): wait for a target or window to appear, disappear, be enabled/focused or hold a
  value; also usable as a batch action.
- `desktop_batch` per-action `expect` (same conditions): an unmet expectation stops the batch with the step, the
  last state seen, completed steps and the current UI. New `stop_on_error` option (default true).
- `serve --allow-workspace <name>` (repeatable) and `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES`: refuse input unless
  the focused window is on an allowed workspace; `desktop_focus` may only target windows there.
- `desktop_batch` `step_delay_ms` (default 60 ms, 0-2000) between actions for slow toolkits.
- `call --image-out <file>` saves returned screenshots so CLI agents can open them.
- Screen-in-use border overlay (blue observing, orange controlling, red stopped), `status [--waybar] [--follow]`
  for bars, and the `stop` / `resume` panic switch checked before every mutating action. `doctor` reports
  overlay support and stop state.
- Snapshots: static text (label, paragraph, static, caption) at lowest priority; entry and combo values read
  via `GetText`; sliders shown as a percentage of their range; selected tabs and items marked.
- Live test plan in `docs/TESTING.md`.

### Changed
- Pointer input glides to the target in four steps with a 30 ms hover settle before clicks, long presses and
  drags (fixes hover-only controls such as libadwaita tab close buttons).
- Scrolling sends one wheel notch at a time (single large `REL_WHEEL` events were ignored).
- Drags pause after the press and before the release (Swing/Logisim drag and drop).
- Snapshot diffs reset to a full view when the modal scope changes; the status class shows the window class
  instead of an id; the CLI ignores broken pipes.
- `desktop_press` tool description notes that GTK popups can swallow the first click.

### Fixed
- B7: elements scrolled out of a list or scroll pane (GTK4 keeps recycled rows in the tree, with extents under
  the header bar) are no longer reported; elements are clipped against the nearest scroll container and the
  window, and recycled rows left in the AT-SPI cache are discarded.
- B8: selecting an item of a GTK3 combo-box popup by `element_id` now uses the keyboard (`Home`, `Down` x n,
  `Return`); a pointer click landed outside the popup, because its item rects are relative to the popup surface.
- GTK4 table rows and cells (nautilus list view) are mapped and named from their child labels.
- Gecko: pruned on `VISIBLE` only (it rarely sets `SHOWING`), skipping background tabs; entry and combo values
  are read with a character-count-clamped `GetText`.
- Hyprland 0.57+ Lua configs: `desktop_focus` falls back to `hl.dsp.focus()`, and window selectors are
  validated before interpolation.
- Roles are read from the numeric `GetRole` (GTK4 reports `tab` and `text box`); `SENSITIVE` counts as enabled;
  unnamed editable text views stay inputs; maximum depth raised from 24 to 40; libadwaita alert dialogs
  (no `STATE_MODAL`) scope snapshots.

### Known limitations
- B9: in a GTK file chooser the first click on *Save* after typing a name with completions only dismisses the
  completion list (GTK popup grab). Click again or press `Return`.
- Popup menu items other than combo-box items may be reported at the wrong screen position on GTK3/Wayland.
- Logisim-evolution only accepts file names made of letters, digits, `.` and `_`.

## [0.1.0]

Initial release: MCP server and warm UNIX-socket daemon for Linux/Wayland using live AT-SPI2 accessibility
trees and `/dev/uinput` input, with Hyprland, Sway, X11 and portal backends, Set-of-Mark screenshots,
`desktop_snapshot` with stable element IDs and diffs, `desktop_batch`, `doctor`, an AUR PKGBUILD and CI.
