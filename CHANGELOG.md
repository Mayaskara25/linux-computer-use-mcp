# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.2.1] - 2026-12-09

### Added
- `desktop_zoom` (read-only): full-resolution crop of a screen or screenshot region with optional `2x`/`3x` nearest-neighbour upscaling and `max_width` cap; preserves the stored `coord_space:"screenshot"` transform.
- `desktop_ocr` (read-only, optional `tesseract` CLI): OCR visible text in the focused window, a named window, or a region (`--psm 11 tsv`, confidence filter default 60, private `0600` temp image), returning compact screen-coordinate lines (`o1 "File" @x,y wxh`). `doctor` reports `tesseract` as an optional check.

### Security
- Lock-screen guard: all mutating input and focus tools (including each step of `desktop_batch`) are refused while the session is locked (detected via logind `LockedHint` with `/proc` screen-locker detection for `hyprlock`/`swaylock`/`gtklock`/`waylock`). Read-only tools stay allowed; `doctor` reports the session lock state.
- `desktop_get_text` never reads the contents of password fields, even when a toolkit exposes them unmasked.
- Added SECURITY.md with private vulnerability reporting.
- Pixel captures of a window on a workspace that isn't on screen are no longer silently wrong:
  `desktop_ocr` refuses with the reason, and `desktop_snapshot` keeps the tree but omits the
  screenshot (previously both captured whatever was visible at that position, i.e. another app).

### Changed
- The GitHub repository is now `Mayaskara25/linux-computer-use-mcp` (old URLs redirect). The crate,
  binary and package keep the name `linux-desktop-mcp`.

## [0.2.0] - 2026-12-09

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
- `desktop_press` tool description notes that GTK popups can swallow the first click, and recommends
  `expect {state:"focused"}` before typing in web content.
- `desktop_type` adds `warning: no editable element has focus; text may have gone nowhere` when elements are
  focused but none can take text (one AT-SPI2 cache read, no walk); it still types.

### Fixed
- B7: elements scrolled out of a list or scroll pane (GTK4 keeps recycled rows in the tree, with extents under
  the header bar) are no longer reported; elements are clipped against the nearest scroll container and the
  window, and recycled rows left in the AT-SPI cache are discarded.
- B8: selecting an item of a GTK3 combo-box popup by `element_id` or name target no longer clicks (the popup's item
  rects are relative to the popup surface). It runs the item's AT-SPI2 `click` action, falling back to keys
  relative to the highlighted item, then re-reads the combo and fails if it does not show the requested item.
  Popup items above the combo (negative coordinates) are no longer dropped from the tree.
- Qt child dialogs: name targets and snapshots clicked at the wrong offset (main-window origin instead of the
  dialog's) when the dialog was not yet the focused window; each toplevel of an app now uses its own origin (read
  from its own screen extents when the compositor has not listed it yet), and a dialog's snapshot no longer
  includes the main window's menu bar.
- Modal scope no longer hides an open dropdown (menu / combo popup items) that the toolkit does not tag as part
  of the dialog.
- `desktop_focus` on the window that was just snapshotted keeps the screenshot transform (`coord_space:"screenshot"`).
- `text_format:"verbose"` keeps values and state flags (`="value"`, `[checked]`, `[expanded]`, `[collapsed]`).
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
