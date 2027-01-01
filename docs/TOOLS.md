# MCP Tools Reference

`linux-desktop-mcp` exposes 27 MCP tools (28 with a virtual screen) over `stdio` (or the local UNIX-socket daemon via `linux-desktop-mcp call <tool> '<json>'`).

Every mutating tool (`desktop_press`, `desktop_double_click`, `desktop_long_press`, `desktop_drag`, `desktop_scroll`, `desktop_type`, `desktop_fill`, `desktop_hotkey`, `desktop_focus`) and `desktop_batch` accepts `observe` (`"none"` / `"diff"` (default) / `"full"`) and `settle_ms` (default `150`, range `0–5000`) and appends the resulting snapshot to its response, so no separate snapshot call is needed after an action.

---

## Observation & Vision

| Tool | Behavior | Key Parameters |
| :--- | :--- | :--- |
| `desktop_snapshot` | Compact AT-SPI2 element list with stable IDs (`e17 btn Save`, `e18 in "Search" =hello *`, `e19 chk Wrap ✓ !dis`). IDs survive UI changes within a window. | `window_id` (default focused, or `"all"`), `mode` (`auto` / `full` / `diff`), `root`, `filter {role, name}` (`name` also searches values and what is scrolled out of view), `query` (search the last snapshot, see below), `fresh` (with `query`: read the window again), `interactive_only`, `denoise` (default `true`), `scope` (`auto` / `window`; open modal dialogs are scoped to by default), `max_tokens` (default `1500`), `max_elements`, `coords` (`@x,y,wxh`, implied by `include_screenshot`), `text_format` (`compact` / `verbose`), `include_screenshot`, `annotate_som` (default `true`), `max_width` (default `1280`, `0` native), `format` (`jpeg` / `png`), `quality` |
| `desktop_get_text` | Full name, AT-SPI2 Text-interface content, and Value of an element (snapshot names are truncated at 40 chars). Refuses password fields. | `element_id`, `target`, `max_chars` (default `2000`) |
| `desktop_zoom` | Full-resolution or `2x`/`3x` nearest-neighbour crop of a screen or screenshot region. Read-only; preserves the stored screenshot `coord_space`. | `x`, `y`, `width`, `height`, `coord_space`, `scale` (`1` / `2` / `3`), `max_width`, `format`, `quality` |
| `desktop_ocr` | OCR visible text via optional `tesseract` CLI. Defaults to the focused window and returns compact `o1 "File" @x,y wxh` lines in screen coordinates. Read-only; reads whatever is visibly rendered on screen. | `window_id`, `region {x, y, width, height}`, `coord_space`, `min_conf` (default `60`), `max_tokens` (default `1500`) |
| `desktop_list_windows` | Enumerate open windows (`id`, `class`, `title`, `rect`, `focus`, `pid`). | *(none)* |
| `desktop_cursor` | Report current cursor position vs. where the agent last placed it (`user_moved` indicates human takeover). | *(none)* |
| `desktop_review` | Post-task summary: input actions taken, each target's current state, and windows opened/closed. | `all` |

### Searching a snapshot

`desktop_snapshot {"query": "order 118 open"}` searches the snapshot the session already has and returns only the matches,
under their heading and row:

```text
Window: [firefox] Orders (0x55d0)
1 match for "order 118 open" in the snapshot from 12 s ago (640 elements; fresh:true reads the window again)

e4 h March:
e410 row "Order 118":
  e412 btn Open
```

- **What matches:** full names and field values, ignoring case, also the part a list line cuts off. Every word must occur, in
  any order, as part of a word or whole. Words may be spread over one table row, list item or tree item; then the elements
  that add a word to the row's name are listed. With `filter.role`, all elements of that role in the matching row are listed
  (`{"query": "order 118", "filter": {"role": "btn"}}`). `root`, `filter.name` and `interactive_only` narrow it further.
- **Which window:** without `window_id`, the window of the last snapshot (not the focused one).
- **When the window is read again:** with `fresh: true`; when there is no snapshot of that window; after the session sent input,
  waited or asked for the screen without a snapshot since; when the window's title changed; and when nothing matched in a
  snapshot that was partial. The reply says which. Changes the app or the user made meanwhile are not noticed: check the age.
  A new read covers up to 8000 elements, scrolled-out ones included.
- **Limits:** 20 matches in document order, then `… N more`; with your own `max_tokens`, as many as fit. The IDs can be used
  right away. The next plain snapshot still diffs against the last plain one.
- Matches behind an open dialog are marked. Password contents are never searched. Not available with `--vision-only`.

---

## Input & Window Control

| Tool | Behavior | Key Parameters |
| :--- | :--- | :--- |
| `desktop_launch` | Virtual screen only (`serve --virtual-screen`): start a program and wait for its window. An argument list, never a shell line. | `argv` (required, e.g. `["gimp", "/home/me/a.png"]`), `wait_ms` (default `10000`, max `60000`) |
| `desktop_focus` | Focus a window (`window_id`) or an accessible element (`element_id` / `target`). | `window_id`, `element_id`, `target`, `pointer` (`false`: background only, `true`: real, omit: auto), `action_settle_ms` |
| `desktop_press` | Click by `element_id`, name `target`, or `(x, y)`. Supports AT-SPI2 background actions before falling back to `/dev/uinput`. | `element_id`, `target`, `x`, `y`, `button` (`left` / `right` / `middle`), `action`, `pointer`, `action_settle_ms`, `coord_space` |
| `desktop_double_click` | Double-click an `element_id`, `target`, or `(x, y)`. | `element_id`, `target`, `x`, `y`, `button`, `coord_space` |
| `desktop_long_press` | Press and hold a mouse button on an `element_id`, `target`, or `(x, y)`. | `element_id`, `target`, `x`, `y`, `button`, `duration_ms`, `coord_space` |
| `desktop_drag` | Smooth interpolated drag between two elements or points. | `from_id`, `from_target`, `x1`, `y1`, `to_id`, `to_target`, `x2`, `y2`, `steps`, `coord_space` |
| `desktop_scroll` | Scroll `dy` wheel notches (`> 0` up, max `10`) or `dx` horizontally at an element or point; reports pixels moved. | `element_id`, `target`, `x`, `y`, `dx`, `dy`, `coord_space` |
| `desktop_type` | Sets text value via AT-SPI2 in the background when supported, otherwise types US keycodes via `/dev/uinput` with automatic `wl-copy`/`xclip` + `Ctrl+V` Unicode fallback. | `text` (required), `element_id`, `target`, `replace`, `submit`, `pointer`, `action_settle_ms`, `use_clipboard`, `restore_clipboard`, `paste_keys` |
| `desktop_hotkey` | Press a key chord, e.g. `["ctrl", "shift", "p"]`. | `keys` (required, non-empty array) |
| `desktop_window` | Move and/or resize a window without focusing it; replies with the rectangle it really has (a tiled, maximized or minimum-size window may get something else). Coordinates as in `desktop_list_windows`. Not for fullscreen windows; on Hyprland and Sway only floating ones; GNOME needs the current extension (`setup`, then log in again). | `window_id` (required), `x`, `y`, `width`, `height` (at least one) |

---

## Batching, Synchronization & Screen Leases

| Tool | Behavior | Key Parameters |
| :--- | :--- | :--- |
| `desktop_batch` | Execute up to 100 `{tool, args, expect?}` actions in order, then return one observation. Waits `step_delay_ms` (default `60`, `0–2000`) between steps so slow toolkits (GTK dialogs, Electron) settle. Over 20 steps, a successful report groups plain steps (`1-34 ok`), and no step past the 20th starts after 50 s (the lock is held throughout). | `actions` (required, 1–100 items), `step_delay_ms`, `stop_on_error` (default `true`: stops at first error or unmet `expect` and reports step, last state, completed steps, and current UI). Or `lanes` instead of `actions`: see [Lanes](#lanes-several-windows-at-once) |
| `desktop_wait_for` | Poll until a `target` or `window` `appears`/`disappears`, is `enabled`/`focused`, or matches a `value`. Read-only; also usable inside `desktop_batch`. | `target` / `window`, `state`, `value`, `timeout_ms` (default `5000`, max `30000`) |
| `desktop_status` | Tell the user, on screen, what the agent is doing; `done: true` shows "Agent finished", ends the agent's handover and refocuses the window the user was in. Sends no input. | `note` (max 80 chars), `done`, `stay` (with `done`: keep the agent's window in front) |
| `desktop_wait` | Fixed settle delay for UI transitions. | `ms` (required) |
| `desktop_request_screen` | Request a short real-input step lease (`mode: "steps"`) or an ongoing screen handover (`mode: "handover"`) via the overlay prompt; also used to poll, update `estimate_s`, cancel, or end (`done: true`) a request. | `window_id`, `mode`, `reason`, `estimate_s` (`1–1800`), `steps` (1–10 items), `deadline_s`, `wait_ms` (default `0`, max `30000`), `request_id`, `cancel`, `done` |

---

## On-Screen Overlay Canvas (Non-Input)

These tools draw click-through visual feedback on the `wlr-layer-shell` overlay without injecting input:

| Tool | Behavior | Key Parameters |
| :--- | :--- | :--- |
| `overlay_bubble` | Show an on-screen agent bubble (streaming text, status indicator, interactive choices, optional Stop button). | `text` (required), `id`, `streaming`, `status` (`thinking` / `speaking` / `acting` / `asking`), `anchor` (`"corner"`, `element_id`, or `{x, y}`), `choices`, `show_stop`, `wait`, `timeout_ms`, `ttl_ms` |
| `overlay_text` | Display a floating Markdown text card on screen (pinned or timed). | `text` (required), `id`, `x`, `y`, `coord_space`, `near_id`, `side` (`above` / `below` / `left` / `right`), `max_width`, `pinned`, `ttl_ms` |
| `overlay_image` | Display a local PNG/JPEG image card on screen (`<= 20 MiB` regular file). | `path`, `x`, `y` (required), `id`, `coord_space`, `max_width`, `max_height`, `caption`, `pinned`, `ttl_ms` |
| `overlay_draw` | Draw a click-through `point`, `box`, `circle`, or `arrow` annotation on screen. | `kind` (required), `id`, `element_id`, `x`, `y`, `width`, `height`, `radius`, `x1`, `y1`, `x2`, `y2`, `coord_space`, `label`, `color`, `ttl_ms` |
| `overlay_clear` | Remove one of this session's canvas items by `id`, or all of them if omitted. | `id` |

---

## Name Targets & Batching Pattern

Anywhere an `element_id` is accepted (including `from_target`/`to_target` for `desktop_drag` and inside `desktop_batch`), you can pass a name target:

```json
{ "name": "Save", "role": "btn", "nth": 0, "exact": false }
```

- Resolved at execution time from a fresh walk of the focused window (an open modal dialog is searched first).
- `role` accepts abbreviations (`btn`, `in`, `cmb`, `mi`, `tab`, `chk`, …) or full AT-SPI2 role names; `name` is a case-insensitive substring unless `exact: true`; `nth` indexes in document order.
- Unmatched targets retry until `timeout_ms` (default `1500`, max `10000`), then fail listing up to 8 candidates. Multiple matches without `nth` use the first match and report it (`matched 3; used first`).
- In web content, attach `expect: { target, state: "focused" }` to the click that should focus an input field before `desktop_type` (a banner can steal the click; `desktop_type` also warns when nothing editable has focus).

Prefer a single `desktop_batch` with name targets and `expect` over multiple agent turns:

```json
{
  "actions": [
    { "tool": "desktop_press", "args": { "target": { "name": "Save As", "role": "mi" } }, "expect": { "window": { "title": "Save As" } } },
    { "tool": "desktop_type", "args": { "text": "x.odt" } },
    { "tool": "desktop_press", "args": { "target": { "name": "Save", "role": "btn" } }, "expect": { "window": { "title": "Save As" }, "state": "disappears" } }
  ]
}
```

### Filling a form: `desktop_fill`

Several fields of one window in one call, always in the background (AT-SPI only: no keys, pointer or clipboard):

```json
{
  "window_id": "Signup",
  "fields": [
    { "name": "Full name", "value": "Ada Lovelace" },
    { "name": "Plan", "value": "Pro" },
    { "name": "I agree to the terms", "value": true }
  ],
  "submit": "Create account"
}
```

- 1–30 fields `{name, role?, near?, nth?, value}`. A string replaces a field's text or picks a dropdown's option. A
  boolean sets a check box, switch, toggle button or radio button (`true` only); one already right is left alone.
- `name` is the field's label, as for a name `target`; an exact label wins over a longer one. A field without a name
  of its own (GTK3; a Qt5 dropdown is named after its choice) takes `near` instead. Unlike a `target`, several matches are an error, not "used first".
- All fields are found first. If one is missing, ambiguous, a password, disabled, or has no background action (GTK4
  check boxes), nothing is written and every problem is listed.
- Each value is then read back from the app (3 s in total) and reported per field as `ok` or what it holds. If any is
  not confirmed, the call is an error naming the fields that are right.
- `submit` presses that button only when every field is confirmed. `--confirm-before` applies to it as to
  `desktop_press`.
- Works as a `desktop_batch` step and in `lanes` (where the window is the lane's).
- In a hidden Firefox, a check box, a number field or a value that already read as wanted is reported as unconfirmed, so
  such a call is an error and `submit` is not pressed: see [below](#firefox-on-a-hidden-workspace). Firefox 162 also
  offered no options for a `<select>` in the background, visible or hidden.

### Lanes: several windows at once

Background work in different apps can run in parallel. Send it in one call, with a lane per window:

```json
{
  "lanes": [
    { "window_id": "0x1", "actions": [{ "tool": "desktop_type", "args": { "target": { "name": "Title" }, "text": "Report" } }] },
    { "window_id": "0x2", "actions": [{ "tool": "desktop_press", "args": { "target": { "name": "Refresh" } }, "expect": { "target": { "name": "Up to date" } } }] }
  ]
}
```

- 2–6 lanes, up to 100 steps in total. Steps: `desktop_press`, `desktop_type`, `desktop_focus` (on an element), `desktop_fill`, `desktop_window` and `desktop_terminal` (the lane's window), `desktop_tab`, `desktop_get_text`, `desktop_wait`, `desktop_wait_for`. No real input.
- Name targets search the lane's window. `element_id` works only for the window you snapshotted last.
- A lane that fails doesn't stop the others. Lanes on the same app take turns.
- The panic stop, or the client disconnecting, ends every lane (and a normal batch) before its next step.

### Browser tabs: `desktop_tab`

Reads and uses the page a Chromium or Electron window shows, through the browser's DevTools port: no focus, no pointer,
also on a hidden workspace. **Off unless you turn it on**, in two steps:

1. Start the browser with a DevTools port and a profile of its own (Chrome 136 and later ignore the port for the normal
   profile, so it can't be your everyday one):

   ```sh
   google-chrome-stable --remote-debugging-port=9222 --user-data-dir="$HOME/.local/share/agent-chrome"
   ```

2. Name the port to the server: `linux-desktop-mcp serve --devtools-port 9222` (repeatable), or
   `LINUX_DESKTOP_MCP_DEVTOOLS_PORTS=9222,9223`.

Only then is the tool listed. The server never starts a browser this way, scans for ports or changes browser settings.
Read [what an open port means](SAFETY.md#browser-tabs-devtools) first.

```json
{ "window_id": "Signup" }
{ "window_id": "Signup", "target": { "name": "Full name" }, "text": "Ada" }
{ "window_id": "Signup", "target": { "name": "Create account", "role": "btn" }, "press": true }
{ "window_id": "Signup", "key": "enter" }
```

- `window_id` alone reads: one line per element (role, name, value, state), limited like a snapshot. Password values are
  never read. No element IDs: target by name.
- `target` `{name, role?, near?, nth?}` matches as in `desktop_fill`; several matches are an error.
- `press` clicks the element. `text` replaces a field's text (`replace: false` appends) or picks a `<select>` option by
  its label; it is read back, and a page that rewrote it is reported. `key` is one of `enter`, `tab`, `escape`, `up`,
  `down`, `left`, `right`, `pageup`, `pagedown`, sent to `target` or else to what has the focus. The reply shows what
  changed once the page is quiet (2 s at most).
- The window's tab is found by its title, on a port that the window's own process (or a parent or child of it) listens
  on. If two tabs or windows can't be told apart, nothing is done.
- Refused: password fields, the browser's own pages (`chrome://`, extensions), a button something else covers, file
  choosers, download links. A dialog the page opens stops the page; answering it is up to you or the desktop tools.
- Frames from the same site are included, frames from another site are not (the reply says how many).
- A step in `desktop_batch` and in `lanes` (the lane's window). The panic stop, `--read-only` (reading stays),
  `--allow-workspace` and `--confirm-before` (`press`, and `enter` by the focused element and its form's button) apply.
- Tested with Google Chrome. Electron apps started with `--remote-debugging-port` should work but are untested.

### Firefox on a hidden workspace

A hidden Firefox updates its accessibility tree late, at times by half a minute. Its page is still found after it changes its
title, unless the window has several tabs and the page was never read under its old title. Writing to the same field again
before Firefox has noticed the last write is refused, since it would mix the two texts. For longer work in Firefox, keep its
window visible or use `serve --virtual-screen`.

Measured with Firefox 162 on a hidden GNOME workspace: after a write, its values are often one step behind (and a second
`SetTextContents` can be applied to the old text), and they catch up by themselves only after up to about 30 s. `GrabFocus`,
`ScrollTo`, extents, caret and attribute calls, and writing again did not refresh them. So `desktop_fill` confirms a field
there only when its text was seen to change to the wanted one.

---

## Terminals (opt-in)

A terminal has no accessibility tree worth using, and typing into one takes the keyboard. With `serve --terminals
tmux,kitty,wezterm` (any of them; also `LINUX_DESKTOP_MCP_TERMINALS`; with `serve --socket` too) agents get
`desktop_terminal`, which reads and types through the program's own control channel: no focus change, also on a hidden
workspace. Off by default and then not listed. [What turning it on means](SAFETY.md#terminals).

If Stop interrupts typing before Enter, Resume leaves the partial line in place. The same server blocks more input to that pane. Read the pane first. If cancelling the line is appropriate, send `{"keys":["ctrl+c"]}` alone, then retry. Ctrl+C can interrupt a running program.

| Argument | |
|---|---|
| `window_id` (required) | The terminal window. |
| `text` | Typed exactly as given: no key names or escapes. No control characters except newlines. |
| `submit` | Then press Enter. |
| `keys` | After `text`: `enter`, `tab`, `escape`, `up`, `down`, `left`, `right`, `backspace`, `pageup`, `pagedown`, `home`, `end`, `ctrl+a`…`ctrl+z`. |
| `lines` | Last lines of the screen to return (40, at most 200). |

Without `text`, `keys` or `submit` it only reads. The reply is one header line, `[program · directory · cursor line N]`,
and the visible screen of the active pane. After typing, it waits (at most about 2 s) until the screen stops changing; a
command that runs longer is still running, so read again later. It is one step in `desktop_batch` and in a lane.

**Setup**

- **tmux:** nothing. Run your shell in tmux (`tmux new`) in a terminal window of its own. The server uses the default
  socket (under `TMUX_TMPDIR` if set for the server), not `-L`/`-S` ones. Detached sessions have no window and are not
  reachable. A terminal with several tabs, splits or windows in one process (Konsole, gnome-terminal) is refused,
  because which one a window shows can't be told. Several lines at once need a program that asks for bracketed paste
  (bash, zsh, fish and vim do).
- **kitty:** in `kitty.conf`, then restart kitty:
  ```
  allow_remote_control socket-only
  listen_on unix:${XDG_RUNTIME_DIR}/kitty
  ```
  Tabs and splits work. Several kitty windows of one process need different titles. One line at a time.
- **WezTerm:** nothing; it is found through `WEZTERM_UNIX_SOCKET`. With several tabs the focused pane must be in that
  window. One line at a time. Not tested against a real WezTerm yet.

tmux inside kitty or WezTerm needs `tmux` in `--terminals`.

**Refused:** typing into the terminal that this server or its client runs in, or where a known agent program runs; typing at a password prompt (echo off;
only `ctrl+c` works, and a password prompt of a remote host over `ssh` can't be seen); a tmux pane in copy mode or with
`synchronize-panes`; a pane in which another tmux, screen, zellij, dtach or abduco runs.

## Vision Fallback (Canvas & Non-Accessible Apps)

When a window exposes no useful AT-SPI2 tree (terminals, games, canvas apps, some Java apps), `desktop_snapshot` reads its
picture instead, attaches the marked screenshot and lists what it found:

```text
e1 ocr Export @66,72,39x12
e2 ocr "Delete all" @178,71,55x10
e4 ico @57,137,33x33
```

`ocr` is text (needs `tesseract` with `eng` data, e.g. `sudo pacman -S tesseract tesseract-data-eng`) and `ico` an icon or shape
without text. Press them by ID or name like any element; an `ocr` label matches every `role`, since pixels don't tell a
button from a link. This uses real input, and only works while the window is on a visible workspace or a virtual screen.
Reading takes about a second for a full window; an unchanged picture is not read again.

For what isn't labelled:

1. `x`/`y` from the screenshot with `coord_space: "screenshot"`
2. `desktop_zoom` for full-resolution or `2x`/`3x` crops without replacing the stored `coord_space`
3. `desktop_ocr` for text in any region

> **Privacy note:** Unlike AT-SPI2 snapshots, `desktop_ocr` and `ocr` labels read whatever text is visibly rendered on screen and cannot distinguish unmasked password fields.
