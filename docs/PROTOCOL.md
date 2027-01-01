# `linux-desktop-mcp` Local Socket & MCP Wire Protocol (`desktopProtocol: 1`)

This document specifies the local JSON-RPC 2.0 wire contract served by `linux-desktop-mcp serve` (over `stdin`/`stdout`) and `linux-desktop-mcp serve --socket` (over a local Unix domain socket). Once a second package (`saathi`, CLI scripts, or custom clients) connects to the daemon socket, this specification is the public local API contract.

> Status markers used below (releases as in [`ROADMAP.md`](../ROADMAP.md)):
> - **`[0.2.1 live]`** — implemented in the current binary today.
> - **`[0.3]`** — protocol v1 core and background primitives (stack plan Milestone 1).
> - **`[0.4]`** — companion canvas, events and event-driven settling (Milestone 3).
> - **`[0.5]`** — isolated virtual screen and launch (Milestone 4).
>
> Everything marked `[0.3]` or later is part of `desktopProtocol: 1`. Later releases only *add* tools, optional
> arguments, capability fields and event types; clients detect them through `capabilities.desktop`, never by
> version number.

---

## 1. Transport & Authentication

### 1.1 Socket Path Resolution `[0.2.1 live]`
1. Explicit `--socket <PATH>` argument if passed (and not `"default"`).
2. `$XDG_RUNTIME_DIR/linux-desktop-mcp.sock` when `XDG_RUNTIME_DIR` is set and non-empty.
3. `/tmp/linux-desktop-mcp-<uid>/linux-desktop-mcp.sock` inside a directory owned by `<uid>` with strict mode `0700` (symlinks and non-`0700` directories are refused).

### 1.2 Framing & Peer Verification `[0.2.1 live]`
- **Permissions:** Socket file mode is `0600`.
- **Peer credential check:** Every accepted connection is checked with `SO_PEERCRED`; connections whose `cred.uid()` does not equal the daemon's real UID (`getuid()`) are closed before reading a single byte.
- **Framing:** Newline-delimited UTF-8 JSON-RPC 2.0 (`\n` per message, no embedded newlines). Maximum line length is **16 MiB** (`16_777_216` bytes); oversized lines return an error / close the stream to prevent OOM DoS.
- **Notifications:** JSON-RPC messages without an `"id"` field (e.g. `notifications/initialized`) produce no response line.

### 1.3 Multi-Client Concurrency & Session Isolation `[0.3]`
- Each accepted Unix socket connection (and the single stdio connection) gets its own isolated **`ClientSession`** holding:
  - `client_name` (from `initialize`; default `"socket-client"` / `"stdio"`),
  - `elements` & `ids` (`e1`, `e2`, … element registry),
  - `prev_view` (baseline for `mode: "auto" | "diff"` snapshots),
  - `last_shot` (`ShotTransform` mapping `coord_space: "screenshot"` pixels to logical screen coordinates),
  - the canvas items it created and its event subscriptions (`[0.4]`).
  Element IDs are only valid in the session that issued them.
- **Concurrency:** Read-only tools (`desktop_list_windows`, `desktop_snapshot`, `desktop_get_text`, `desktop_zoom`, `desktop_ocr`, `desktop_wait_for`, `desktop_cursor`) execute concurrently across sessions. Mutating tools (`desktop_focus`, `desktop_press`, `desktop_double_click`, `desktop_long_press`, `desktop_drag`, `desktop_scroll`, `desktop_type`, `desktop_fill`, `desktop_tab` (with an action), `desktop_hotkey`, `desktop_window`, `desktop_batch`, `desktop_launch`) take a daemon-wide `input_lock`:
  - **Real input** (uinput, window focus, clipboard, launches, screen leases, handover restore) and a `desktop_batch` with `actions` hold it alone, a batch for its whole duration.
  - **Background actions** (`pointer: false`, §3.1) share it: actions on different apps run at the same time, across sessions, and actions on the same app (same process; same window if the process is unknown) take turns. If the target window can't be told in advance, the call runs alone.
  - The lock is fair: once real input waits, no new background action starts.
  - A call without `pointer` starts as a background action. Before it falls back to real input it gives up its shared access, waits to be alone, and checks panic stop, session lock, `--read-only`, workspace, pending screen request and handover again.
- **Limits:** at most **32** concurrent sessions; further connections receive one error line (`Too many sessions`) and are closed.
- **Keepalive:** There is no idle disconnect between requests, so persistent clients (`saathi serve`) may hold a warm connection indefinitely. Once the first byte of a line has arrived, the rest of the line must arrive within **10 s** or the connection is closed. `{"jsonrpc":"2.0","id":1,"method":"ping"}` → `{"jsonrpc":"2.0","id":1,"result":{}}` is accepted at any time (`[0.2.1 live]`).

```json request
{"jsonrpc":"2.0","id":2,"method":"ping"}
```
```json response
{"jsonrpc":"2.0","id":2,"result":{}}
```

---

## 2. Handshake & Version Negotiation

### Request
```json request
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"saathi","version":"0.1.0"}}}
```

### Response `[0.3]`
Fields that depend on the machine are `"*"` here (it matches anything, see §7). Typical values: `backend` `"hyprland"`,
`allowedWorkspaces` `["9"]`, `backgroundInput` / `cursorQuery` / `eventSettle` `true`, `version` `"0.6.0"`.
```json response
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocolVersion": "2024-11-05",
    "desktopProtocol": 1,
    "capabilities": {
      "tools": {},
      "desktop": {
        "backend": "*",
        "readOnly": false,
        "allowedWorkspaces": "*",
        "virtualScreen": false,
        "backgroundInput": "*",
        "cursorQuery": "*",
        "overlayCanvas": false,
        "events": true,
        "eventSettle": "*",
        "launch": false
      }
    },
    "serverInfo": {
      "name": "linux-desktop-mcp",
      "version": "*"
    },
    "instructions": "*"
  }
}
```

- **Client rule:** Clients depending on `linux-desktop-mcp.sock` MUST verify `result.desktopProtocol == 1` and fail fast with an upgrade message on a mismatch. A new `desktopProtocol` number is only issued for a breaking change (removed/renamed tool or field, changed error prefix, changed semantics).
- **Capability rule:** Clients MUST ignore unknown fields in `capabilities.desktop`, and MUST check the relevant flag before using a feature: `backgroundInput` (`pointer:false`), `cursorQuery` (`desktop_cursor` returns real positions), `overlayCanvas` (`overlay_*`, `[0.4]`), `events` (`desktop/subscribe`, `[0.4]`), `eventSettle` (`settle: "auto"`, `[0.4]`), `launch` (`desktop_launch`, `[0.5]`), `virtualScreen` (`[0.5]`). A flag is `true` only when the feature works on the current desktop, not merely when it is compiled in.
- **`backend`** is informational (logs, `status`). Clients MUST NOT branch on its value; they use the capability flags.
- **Activity attribution:** `params.clientInfo.name` is recorded on the session and published to `$XDG_RUNTIME_DIR/linux-desktop-mcp/state-<pid>.json` (`client` field) when that session is the active observer/controller, so `status` / `--waybar` show e.g. `saathi controlling (thunar)`.

---

## 3. Guard & Error Semantics

JSON-RPC protocol errors use standard negative codes (`-32700` parse error, `-32600` invalid request, `-32601` unknown method, `-32602` invalid params).

Tool execution or safety-guard rejections return a normal MCP tool result with `"isError": true` and a deterministic human-readable prefix in `content[0].text` so callers (`saathi`'s gate and loop runner) can classify them reliably. **These prefixes are frozen for `desktopProtocol: 1`**; text after the prefix may change.

| Condition | Prefix / Exact Substring | Status |
|---|---|---|
| Panic stop engaged (`linux-desktop-mcp stop` or canvas `[Stop]`) | `Input blocked: panic stop is active` | `[0.2.1 live]` |
| Session screen locked (`logind` / `hyprlock` / `swaylock` / …) | `Input blocked: session is locked` | `[0.2.1 live]` |
| Focused or target window outside `--allow-workspace` | `Input blocked: ` … `allowed:` | `[0.2.1 live]`; target-window check for `pointer:false` in `[0.3]` |
| Server started with `--read-only` | `Read-only mode` | `[0.2.1 live]` |
| `pointer: false` requested on element lacking the needed AT-SPI interface | `pointer:false refused:` | `[0.3]` |
| Session limit reached (sent as a JSON-RPC error before closing) | `Too many sessions` | `[0.3]` |
| `element_id` from another session or an old snapshot | `Unknown element:` | `[0.3]` |
| Real input attempted while a screen request awaits user approval | `Input blocked: a screen request is waiting for the user` | `[0.4]` |
| Real input attempted by a session after its handover ended | `Input blocked: handover ended (` | `[0.4]` |
| Real input attempted by another session while a handover is active | `Input blocked: another session has an active screen handover` | `[0.4]` |
| Canvas unavailable on this desktop | result `{ "supported": false }` (not an error) | `[0.4]` |
| `--confirm-before` label on the clicked button (element name, or OCR under raw coordinates); approve it as a `desktop_request_screen` step. Keys are not gated | `Clicking ` … ` needs the user's approval first` | `[0.4]` |
| `desktop_launch` without a virtual screen | `Launch blocked:` | `[0.5]` |

Example: an element id this session never received (ids are per session, §1.3):
```json request
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_get_text","arguments":{"element_id":"e99"}}}
```
```json response
{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"Unknown element:*"}],"isError":true}}
```

### 3.1 Which guards apply to what `[0.3]`
| Tool class | Panic stop | Session lock | `--read-only` | Workspace guard |
|---|---|---|---|---|
| Read-only tools | allowed | allowed | allowed | n/a |
| Pointer/keyboard input (uinput or virtual input) | refused | refused | refused | focused window (and target window when an element is named) |
| `pointer: false` input (AT-SPI `Action` / `Selection` / `GrabFocus` / `EditableText`) | refused | refused | refused | **window owning the target element** (the window of the snapshot it came from; elements from an all-windows snapshot are refused) |
| `desktop_launch` `[0.5]` | refused | refused | refused | n/a (virtual screen only) |
| `overlay_*` `[0.4]` | allowed (so a client can show why it stopped) | refused, and existing items are hidden | allowed (no input reaches apps) | n/a |

On a virtual screen `[0.5]` the same rows apply. The host's panic stop and the host's session lock also block virtual-screen input.

---

## 4. Tool Surface Summary

All tools are invoked via `"method": "tools/call"` with `"params": { "name": "<tool>", "arguments": { ... } }`.

### 4.1 Observation & Targeting Tools
| Tool | Purpose | Status |
|---|---|---|
| `desktop_list_windows` | List open windows (`id`, `class`, `title`, `workspace`, `rect`, `focused`, `pid`). | `[0.2.1 live]` |
| `desktop_snapshot` | Walk AT-SPI2 tree (assigning stable `eNN` IDs; returns `full` or `diff`), with optional Set-of-Mark JPEG/PNG screenshot. With `query`, search the last read instead (§4.1.1). | `[0.2.1 live]` |
| `desktop_get_text` | Read full accessible name, text, and value of an `element_id` or `target` (never password field contents). | `[0.2.1 live]` |
| `desktop_zoom` | Crop & upscale a screen/screenshot region while preserving `last_shot` coordinate mapping. | `[0.2.1 live]` |
| `desktop_ocr` | Run Tesseract OCR over the screen, window, or region returning word/line boxes. | `[0.2.1 live]` |
| `desktop_wait_for` | Poll until a `target` or `window` `appears`, `disappears`, becomes `enabled`/`focused`, or matches `value`. | `[0.2.1 live]` |
| `desktop_cursor` | Compositor cursor position vs. the last position this daemon placed the pointer. | `[0.3]` |
| `desktop_review` | This session's input actions since the last review, with each target's state now and the windows opened or closed after them (see Action journal). | `[0.3.2]` |

`desktop_cursor` result:
```json
{"supported": true, "x": 812, "y": 440, "last_agent_x": 640, "last_agent_y": 360, "user_moved": true}
```
Before the agent has moved the pointer, `last_agent_x` / `last_agent_y` are `null` and `user_moved` is `false`
(here on a backend that can query the cursor; the text content carries the result as JSON):
```json request
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_cursor","arguments":{}}}
```
```json response
{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"{\"supported\":true,\"x\":812,\"y\":440,\"last_agent_x\":null,\"last_agent_y\":null,\"user_moved\":false}"}]}}
```
`supported: false` (with the other fields `null`) where the backend has no cursor query. `user_moved` is `true` when the current position differs from the last agent-placed position by more than a few pixels; it is `false` when the agent hasn't moved the pointer yet.

#### 4.1.1 Snapshot search (unreleased)
`desktop_snapshot` with a non-blank `query` (string) searches the session's `elements` and returns one text block, never a
screenshot. `window_id` defaults to the session's snapshot window. The window is walked again (up to 8000 elements, including
scrolled-out ones) only if `fresh: true`, if `elements` belong to another window or are empty, if a mutating tool,
`desktop_wait` or `desktop_request_screen` ran since the last walk, if the window title changed, or if nothing matched
in a partial walk that a fuller one can improve on (a plain snapshot, a page still loading). The text states the age of the read or why it was repeated, the element count, and whether the read was partial.
`prev_view` is kept, unless the window changed or IDs started over. Listed IDs count as shown. `root`, `filter`,
`interactive_only`, `coords`, `text_format` and `max_tokens` apply; `mode`, `scope`, `denoise`, `max_elements` and the
screenshot options don't. An unknown `root` fails with `Unknown element:`, a `--vision-only` daemon with `vision-only mode`.
Name targets and searches share `elements`, so a search after a name target covers that walk.

### 4.2 Input & Action Tools
Every mutating tool accepts `"observe": "none" | "diff" | "full"` (default `"diff"`) and `"settle_ms": 0..5000` (default `150`).

**`"settle": "fixed" | "auto"` `[0.4]`** (the observation settle; background actions already settle on events in 0.3, see §4) (default `"fixed"`, so existing clients see no change): with `"auto"`, the daemon waits after the action until no AT-SPI change events (`children-changed`, `state-changed`, `text-changed`, `bounds-changed`) and no window events have arrived for 50 ms, up to `settle_ms` (default `1000` in auto mode), then observes. The result includes `settled_ms=<N>`. Where events aren't available (`eventSettle: false`) `"auto"` behaves as `"fixed"`.

| Tool | Key Arguments | Status |
|---|---|---|
| `desktop_focus` | `window_id`, or `element_id`/`target` with `pointer?: bool` (`GrabFocus` when `false`). | `[0.2.1 live]` + `pointer:false` in `[0.3]` |
| `desktop_press` | `element_id` \| `target` \| `(x, y, coord_space)`, `button?`, `action?`, `pointer?: bool`. | `[0.2.1 live]` + `action`/`pointer` in `[0.3]` |
| `desktop_double_click` | `element_id` \| `target` \| `(x, y, coord_space)`, `button?`. | `[0.2.1 live]` |
| `desktop_long_press` | `element_id` \| `target` \| `(x, y, coord_space)`, `duration_ms?`. | `[0.2.1 live]` |
| `desktop_drag` | `from_id`/`from_target`/`(x1,y1)` → `to_id`/`to_target`/`(x2,y2)`, `steps?`. | `[0.2.1 live]` |
| `desktop_scroll` | `dx`, `dy`, optional `element_id` \| `target` \| `(x, y)`. | `[0.2.1 live]` |
| `desktop_type` | `text`, `use_clipboard?`, `restore_clipboard?`, `paste_keys?`; `[0.3]` adds `element_id`/`target`, `replace?: bool`, `pointer?: bool`. | `[0.2.1 live]` + additions in `[0.3]` |
| `desktop_fill` | `window_id`, `fields: [{name \| near, role?, nth?, value: string \| bool}]` (1–30), `submit?` (button name). Always background (below). | `[0.7]` |
| `desktop_tab` | `window_id`, `target?: {name \| near, role?, nth?}`, `text?`, `replace?`, `press?`, `key?`. Listed only with `serve --devtools-port` (below). | `[0.7]` |
| `desktop_hotkey` | `keys: ["ctrl", "s"]`. | `[0.2.1 live]` |
| `desktop_window` | `{ window_id, x?, y?, width?, height? }`: move and/or resize a window (below). | `[0.7]` |
| `desktop_batch` | Up to 100 ordered `{ tool, args, expect? }` steps with `step_delay_ms` and single trailing observation; or `lanes`, background steps on several windows at once (below). | `[0.2.1 live]` |
| `desktop_request_screen` | Ask user for a short screen lease (`steps`) or interactive handover (`mode: "handover"`, `estimate_s`) on an allowed window; poll/cancel, update `estimate_s`, or end (`done: true`) via `request_id`. | `[0.4]` |
| `desktop_launch` | `argv: ["firefox", "--new-window"]`, `wait_ms?` (default 10000). Listed only when `capabilities.desktop.launch` is `true`. | `[0.5]` |

**Input modes `[0.3.1]`:** `desktop_press`, `desktop_type` and element `desktop_focus` take `pointer?: bool`.
- Omitted (auto, the default): with an element, the AT-SPI path runs first, in the background (action/Selection, `EditableText`, `GrabFocus`). If the app refuses it, the snapshot's window is focused, the focus is verified, and real input follows in the same call; the reply ends with `(auto: background input refused: …)`. A window on a hidden workspace is never focused: the call fails with `hidden workspace` (suggesting `desktop_request_screen`) and no input is sent. A press with an explicit `action` never falls back to a click. Without an element, input is real, as before.
- `false`: background only; refusals fail with `pointer:false refused:`.
- `true`: real input (presses still prefer AT-SPI actions).

**Background reach `[0.3.2]`:** `desktop_type` into a non-editable dropdown selects the option of that name (AT-SPI `Selection`, verified). Name targets also match web-page elements outside the visible area, which are pressed through AT-SPI and never clicked; `target.near` (text) picks, among several matches, the one closest to an element mentioning it (same row first). `serve --vision-only` disables the tree: snapshots carry a screenshot only, and `element_id`/`target` fail with `vision-only mode`.

**Action journal `[0.3.2]`:** `desktop_review` (`all?: bool`, read-only) reports, as text, this session's input actions since the last review (or all, most recent 40): each one's request and first reply line or error; for element actions, the target's state now against before; windows opened, closed or retitled after each action; for keys, the window that had focus; and elements that appeared in the session window since the first reviewed action. Password text is never shown. Once per review period, the reply to the third input action since the last review ends with a one-line hint naming `desktop_review`.

**Input safety `[0.3.1]`:** an `element_id` that never appeared in this session's output fails with `was never shown to you` (IDs are not sequential, so a guessed ID can be any element). Keystrokes (`desktop_hotkey`, `desktop_type` without an element) fail with `Keyboard focus moved to` when another window took focus since the session last focused or clicked one, because the user may be typing there.

**`desktop_press` action selection `[0.3]`:** with `action` given, the AT-SPI action whose name matches it (case-insensitive) is run, else the call fails listing the available names. Without `action`, the first of `click`, `press`, `activate`, `jump`, `open`, `toggle`, `check`, `uncheck` is run; list items with no action but a parent implementing `Selection` use `SelectChild`. If none applies: with `pointer: true` the element is clicked with the pointer (auto: see Input modes); with `pointer: false` the call fails with `pointer:false refused:` and no input is sent. With `pointer: true`, elements with a menu role (`menu`, `menu item`, `menu bar item`) whose only usable action is "Show Menu" (Qt) use that action. Not with `pointer: false`: XWayland apps open the popup on the visible workspace, i.e. over the user's work; pass `action: "Show Menu"` explicitly to accept that.

**`pointer: false` timing and name targets `[0.3]`:** apps apply AT-SPI actions asynchronously and drop actions that arrive while they are busy, while `DoAction` always reports success. So after a successful `pointer: false` press, focus or type the daemon, still holding the app's turn and its share of `input_lock`, listens to the target app's AT-SPI events (subscribed just before the action) and returns once the app has reacted and then been quiet for 80 ms, at most 1500 ms. If the app sent no events at all, the result gains a line starting `(settle: the app sent no accessibility events` (also shown in batch reports): the action may have been ignored, or the app may not report it (Firefox on a hidden workspace, Qt menus), so the note asks to check the effect before retrying. After the settle, new windows of the target window's process that appeared on another workspace (popups and dialogs that XWayland and Qt place on the visible workspace) are moved to the target's workspace, noted as `(moved N window(s) …)`. With an explicit `action_settle_ms` (0..5000), or when events can't be subscribed, it waits that fixed time instead (default 400; gnome-calculator's `=` needed 300 ms). Post-action `observe` subtracts `action_settle_ms` from its own `settle_ms` so the waits do not stack. A name `target` without `window` searches the session's snapshot window for `pointer: false` calls (and for `expect` after a `pointer: false` batch step), and the focused window otherwise (or the pinned `window_id` of the session's last snapshot for read-only `desktop_get_text` / `desktop_wait_for`). Verify effects with `expect` where it matters. Hidden windows: Firefox does not lay out content that appears while its window is on a hidden workspace (e.g. text a script adds after Submit), so such text has no position and is not listed until the window is shown; field values and states do update.

If the app took the focus from the user's window during a background action, the focus is given back at once, while other background actions may still be running (real input can't be). Each action only undoes focus changes and moves windows of its own target's app.

**`desktop_window`:** `window_id` (required) and at least one of `x`, `y`, `width`, `height`, in the logical coordinates of `desktop_list_windows`. It takes no focus and no pointer, is a mutating tool (read-only, panic stop, session lock), is checked against `--allow-workspace` on that window, and during a handover may only change the handover's window. Refused: fullscreen windows, sizes under 50 px or over the desktop, a place leaving less than 50 px of the window on the desktop, tiled windows on Hyprland and Sway, and linux-desktop-mcp's own windows. The reply is the rectangle the window has afterwards, marked `NOT what was asked` when it differs. GNOME needs extension API 4.

**`desktop_terminal`** `[0.7]`: listed only when the server runs with `--terminals`. `{ window_id, text?, submit?, keys?, lines? }`. With `text`, `submit` or `keys` it is a mutating call (read-only, panic stop, session lock, `--allow-workspace` on that window, handover, `--confirm-before` on the line Enter would run, journal); without them it only reads. It sends no keyboard or pointer input and takes no focus. See [Terminals](TOOLS.md#terminals-opt-in).

A later action by `element_id` on a window that has moved or changed size since the snapshot first reads it again.

**Long batches:** in a batch of more than 20 steps that fully succeeds, runs of plain steps are reported as one line (`1-34 ok`). A batch holds the input lock for its whole duration, so no step past the 20th starts after 50 s; the reply says which steps did not run. The panic stop ends a batch before its next step.

**`desktop_batch` lanes:** instead of `actions`, `lanes` is an array of 2–6 `{ "window_id", "actions" }`, each with 1–100 steps and at most 100 in total. Lanes run at the same time; lanes on the same app take turns step by step.
- Background only: `desktop_press`, `desktop_type`, `desktop_focus` (each with an `element_id` or `target`), `desktop_fill` (no `window_id`, or the lane's), `desktop_tab` (likewise), `desktop_get_text`, `desktop_window` and `desktop_terminal` (the lane's own window only), `desktop_wait` and `desktop_wait_for`. `pointer` counts as `false`; `true`, coordinates and other tools are refused. All lanes are checked before anything runs.
- `target` and `expect` search the lane's window unless they name one. `element_id` works only for the window of the session's latest snapshot.
- `stop_on_error` applies inside a lane; a failed lane doesn't stop the others. The panic stop ends every lane before its next step.
- The reply has one block per lane, `lane N [window id] class: ok` or `FAILED`, with its steps and observation, and is an error (`isError`) if any lane failed. Element IDs are shown only for the window of the session's latest snapshot.
- The lanes' actions are listed in `desktop_review` in the order they started. A window change listed after one of them may come from another lane.

**`desktop_type` with a target `[0.3]`:** `element_id`/`target` focuses the element first. With `pointer: false` the text is written through `EditableText` (`SetTextContents` when `replace: true`, else `InsertText` at the caret): no keystrokes, no clipboard use. Elements with role `password text` are refused for `pointer: false` writes, since the result can't be verified without reading the field.

**`desktop_fill`:** a background call on `window_id` under all the rules above: it takes that app's turn and a share of `input_lock` once for the whole call, and checks `--read-only`, the panic stop, the session lock and `--allow-workspace` before each write. Every field is resolved before any is written; a missing, ambiguous, `password text` or disabled field, or a check box without a background action, fails the call with `Nothing was written`. Text is written with `EditableText.SetTextContents`, a dropdown's option is selected, check boxes and radio buttons are pressed. The result is what the app reports when read back (up to 3 s), one line per field; an unconfirmed field makes the reply an error. In a Firefox window that is not on screen, only a text seen to change to the wanted value counts as confirmed. `submit` is pressed only after all are confirmed, and `--confirm-before` covers it and any box it toggles.

**`desktop_tab`:** listed only when the server has DevTools ports (`--devtools-port`, `LINUX_DESKTOP_MCP_DEVTOOLS_PORTS`). It talks HTTP and WebSocket to `127.0.0.1` on such a port, only if every socket listening there belongs to the window's process, its ancestor or descendant, and picks the page target whose title is the window's (less the browser's name); among several, the only visible one, else it refuses, as it does when two windows of the process share the title. Without `text`, `press` or `key` it only reads (`Accessibility.getFullAXTree`) and is not a mutating call. With one of them it is a background action like `desktop_fill`: app turn and shared `input_lock`, `--read-only`, panic stop, session lock, `--allow-workspace`, and those checks plus the tab's identity again right before input. Input is DevTools `Input.*` events; a `<select>` is set with a fixed function of the server's. The reply is one line of what was done and the changed lines of the page (`+`, `-`, `~`), or the whole page after a navigation. A journal entry never holds the text.

**Screen requests `[0.4]`:** when an agent works on a hidden workspace and needs real input (GTK4 check buttons, Qt5 combo boxes, apps with no accessibility tree), it calls `desktop_request_screen` naming `window_id` (must be on a hidden workspace and permitted by `--allow-workspace`), `reason`, and up to 10 real-input `steps` (`desktop_press`, `desktop_double_click`, `desktop_type`, `desktop_hotkey`, `desktop_scroll`, `desktop_drag`, plus the read-only `desktop_wait_for` to wait for a dialog a step opens; short names such as `press` are accepted; steps aimed at another window, with raw coordinates outside the requested window's rect, or with `pointer: false` are refused). Inside a lease, presses on elements are real clicks at the element's current position, keys may go to a dialog of the same app that took focus, and after the last step the lease keeps the window shown (up to 1.5 s) until the app opens or closes a window, so asynchronous dialogs such as file pickers open with focus; windows the app opened are named in the result. File upload from a hidden workspace: one lease clicks the upload button, waits for the picker, presses Ctrl+L and types the path; then press the picker's Open button in the background.
- The call returns immediately with `status: "pending"` (or blocks up to `wait_ms`, max 30000), so the model can keep doing background work while waiting; poll with `{ "request_id", "wait_ms"? }` or cancel with `{ "request_id", "cancel": true }`. One pending request is allowed per session (a new one cancels the old one).
- Optional `deadline_s` (for time-bound tasks) drains a progress bar to auto-deny and reports `status: "expired"` (`"note": "not approved in time"`).
- **Approval:** the overlay displays a pulsing amber border, an amber badge, and an interactive **Allow / Deny** prompt card whose Wayland input region covers only the two buttons (on desktops without layer-shell, `notify-send --wait -A allow=Allow -A deny=Deny` is used when supported). Decisions travel over `approve-<pid>.sock` (`0600`, `SO_PEERCRED` same uid). While any request is pending, the daemon refuses all real (`/dev/uinput`) input from every session (`Input blocked: a screen request is waiting for the user`) while background AT-SPI calls stay allowed, so no MCP client can click Allow itself. *Threat-model note:* `approve-<pid>.sock` accepts any process running as the same user, so an agent that also has a shell could send itself an Allow (and could bypass any desktop-level guard anyway); this guarantee covers the MCP surface.
- **Lease:** on Allow, the server records the user's focused window, pointer position and visible workspace, shows a solid orange border and countdown badge, focuses `window_id`, runs the declared steps (capped by `--lease-max-ms`, default 10 s, hard max 30 s), and always restores focus, pointer and visible workspace via a drop guard. Moving the pointer, changing focus away from the target app, or engaging the panic stop aborts the lease (`status: "aborted"`, `aborted_at_step`) and restores immediately. Finished requests are recorded in `desktop_review`.

**Handover mode `[0.4]`:** when a hidden-workspace task needs ongoing real input (a web editor ignoring accessibility actions, a file picker, a multi-step dialog), either side can initiate a handover, where the user pauses their own work and lets the agent drive its window directly without per-step prompts:
- **Agent asks:** call `desktop_request_screen` with `"mode": "handover"`, `window_id` (must be on an allowed workspace), `reason`, and `estimate_s` (1..=1800 s, no `steps`). The amber card shows **Hand over / Deny**. A normal step request that also carries `estimate_s` — or the next step request after 2 approved step requests for the same window within 5 minutes — shows a third button, **Let it finish**, upgrading the approval to a handover.
- **User offers:** `linux-desktop-mcp handover` sends `"open_picker"` over `approve-<pid>.sock` to every live daemon (never granting a handover and never receiving the token back). Each daemon with candidate sessions issues its own single-use 128-bit random token, 30 s monotonic expiry, and snapshot of its own candidate sessions **in memory**, and publishes `pending_picker` in its `0600` `state-<pid>.json` (spawning/waking the overlay to display the session-picker card). Clicking a row on the overlay sends `"offer_handover"` with that daemon's token to `approve-<pid>.sock` and `"close_picker"` to any other daemons; Cancel sends `"close_picker"`. The daemon validates `"offer_handover"` **solely against its own in-memory issued offer** (never reading client-written files on disk, rejecting forged files, replayed/expired/wrong tokens, unlisted pairs, wrong windows for the session, and sub-200 ms instant claims before the overlay paints). *Threat-model note:* as with `"allow"` on `approve-<pid>.sock`, this socket and `state-<pid>.json` trust same-UID local processes (`0600`, `SO_PEERCRED`), so a same-UID shell process could still send `"open_picker"` (which wakes/spawns the visible overlay picker card on screen), wait ≥200 ms, read the daemon's token from `state-<pid>.json`, and send `"offer_handover"` — just as it could send `"allow"` on a pending prompt or invoke `hyprctl`/`/dev/uinput` directly; it can no longer forge a picker file and grant a handover without asking the daemon to open a picker. The picker card is visible only while the overlay is running (a same-UID process could also stop the overlay or hold its lock first); the workspace switch to the handover window stays visible either way. The agent learns of the offer via `screen.handover` (`state: "offered"`) and a one-time note on its next tool result, and must send `estimate_s` within 20 s or the handover ends.
- **Estimates & grace (no fixed cap):** the agent updates the remaining estimate with `desktop_request_screen { "request_id", "estimate_s" }` (each value ≤ 1800 s; replaces remaining time). The overlay shows the estimate as text (not a draining bar) plus a clickable **Take back** button (sole input region on the badge). If an estimate passes without an update, the badge shows `"agent's estimate passed"` for a 15 s grace period (`HANDOVER_GRACE`), after which the handover ends (`reason: "estimate passed"`). An update inside the grace keeps it active.
- **During a handover:** the screen switches to the agent's workspace and focuses `window_id` (the window is never moved). Real input from the owning session passes without screen requests, confined to `window_id` and newly-opened dialogs of its process on the handover workspace (pre-existing sibling windows, other windows, out-of-window element/scroll/drag coordinates, focus changes, workspace switches, and real input from other sessions are refused). Compositor and system shortcuts are refused across `desktop_hotkey`, `desktop_type` (`paste_keys` and direct typing), and `desktop_batch`: on Hyprland the daemon reads live compositor bindings (`hyprctl binds -j` + active `submap`, matching key names, XKB keycodes, `submap_universal`, and catch-all submaps) when the handover starts and fails closed if reading them fails; the static safety denylist (`Super`/`Meta`, `PrintScreen`/`SysRq`, `Alt+Tab`/`Escape`/`F1`/`F2`/`F4`/`Space`, `Ctrl+Alt+F1..F12`/`Delete`/`Backspace`/arrows) always applies on top and serves as the fallback for backends that cannot enumerate bindings. `--confirm-before` still applies to every click path (`desktop_press`, `desktop_double_click`, `desktop_long_press`, `desktop_drag`, resolved `target`s, and click fallbacks in `desktop_focus` / `desktop_type`): gated clicks need their own approved one-step `desktop_request_screen` request. Background (`pointer: false`) calls keep working. **Pointer movement does not end a handover.**
- **Ending & restore:** ends when the agent calls `desktop_request_screen { "request_id", "done": true }`, the user clicks **Take back** or runs `linux-desktop-mcp takeback` (safe for anyone to run; only ends handovers), the estimate + 15 s grace passes (or 20 s initial window passes), or on panic stop, screen lock, session disconnect, or window close. Every end path restores the user's workspace, focused window, and pointer via `RestoreGuard`. The agent's next real-input call receives `Input blocked: handover ended (<reason>)`.

```json
{"request_id": "r3", "status": "done", "results": [{"step": 1, "tool": "desktop_press", "ok": true, "output": "Clicked Left at (120, 45)"}], "lease_ms": 640, "note": "Lease completed and screen restored."}
```

**`desktop_launch` `[0.5]`:** only available when `capabilities.desktop.launch` is `true`: on a server with `--virtual-screen` that isn't `--read-only`. Never on the host. `argv` is executed directly, never through a shell. Otherwise: `Launch blocked:`.

**Task status `[0.4.1]`:** `desktop_status { "note"?, "done"?, "stay"? }` tells the user what the agent is doing. It sends no input and works in read-only mode.
- `note` is flattened to one line of at most 80 characters and stays on the badge until the next note, `done`, or the session's disconnect. One of `note` and `done: true` is required.
- Without it the badge shows the last action in plain words. A task starts with the first input action (or a second look at the screen within a minute).
- `done: true` ends the task. It is refused once per window that opened on the agent's workspace after its last real input and is still open (a dialog waiting for an answer); calling again accepts it. An active handover of this session ends as with `desktop_request_screen { "done": true }`. Otherwise, if the agent's window still has focus, focus returns to the window the user was in when the task first used real input; `stay: true` skips that.
- `state-<pid>.json` carries it as `status: { "note", "action", "background", "done", "updated_ms" }` for other renderers.

```json request
{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"desktop_status","arguments":{"note":"Cropping the photo"}}}
```
```json response
{"jsonrpc":"2.0","id":8,"result":{"content":[{"type":"text","text":"Status shown to the user"}]}}
```

### 4.3 On-Screen Companion Canvas Tools (Non-Input) `[0.4]`
Forwarded over `$XDG_RUNTIME_DIR/linux-desktop-mcp/overlay.sock` (`0600`, `SO_PEERCRED`) to the single `linux-desktop-mcp overlay` renderer (layer-shell today; the GNOME Shell extension implements the same requests in 0.6). They never post keyboard/pointer input to client apps and return `{ "supported": false }` where no renderer is available.

| Tool | Key Arguments |
|---|---|
| `overlay_bubble` | `id?`, `text`, `streaming?: bool`, `status?: "thinking"\|"speaking"\|"acting"\|"asking"`, `anchor?: "corner"\|element_id\|{x,y}`, `choices?: [string]`, `show_stop?: bool`, `wait?: bool`, `timeout_ms?`, `ttl_ms?` |
| `overlay_text` | `id?`, `text` (markdown spans), `x?`, `y?`, `coord_space?`, `near_id?`, `side?: "above"\|"below"\|"left"\|"right"`, `max_width?`, `pinned?: bool`, `ttl_ms?` |
| `overlay_image` | `id?`, `path`, `x`, `y`, `coord_space?`, `max_width?`, `max_height?`, `caption?`, `pinned?: bool`, `ttl_ms?` |
| `overlay_draw` | `id?`, `kind: "point"\|"box"\|"circle"\|"arrow"`, `element_id?` / coordinates, `label?`, `color?`, `ttl_ms?` |
| `overlay_clear` | `id?` (omit to clear all of this session's items) |

Rules:
- **Ownership:** items belong to the session that created them. A session can update or clear only its own `id`s; all of a session's items are removed when it disconnects.
- **Lifetime:** unpinned items require `ttl_ms` (default 8000, max 600000). Pinned items stay until cleared or the session ends.
- **Streaming:** repeated `overlay_bubble` calls with the same `id` and `streaming: true` replace the text in place; the renderer coalesces to at most 60 frames/s.
- **`overlay_image`:** `path` must be a regular file opened with `O_NOFOLLOW` + `fstat` (no symlinks, FIFOs, devices, sockets, or directories) of at most 20 MiB, PNG or JPEG decoded with dimension/memory limits, readable by the daemon's user; image bytes are never returned to the client.
- **Input region:** surfaces are click-through except the `[Stop]`, `[×]` and choice buttons.
- **`[Stop]`** engages the panic stop in the daemon itself (same code path as `linux-desktop-mcp stop`), then emits `overlay.stop`. It does not depend on the client reacting.
- **Lock:** while the session is locked, canvas calls are refused and existing items are hidden; they reappear after unlock if their TTL hasn't expired.
- **Screen-request prompts:** while a `desktop_request_screen` card is showing, every session's canvas items are hidden (calls still succeed), so nothing can cover the card's reason or steps; they reappear when it closes if their TTL hasn't expired.
- **Limits & identity:** at most 16 simultaneous items per session (updating an existing `id` reuses its slot), max 2000 characters of text and 6 choices per bubble. Canvas surfaces are rendered in a cool slate/cyan style with a mandatory `"agent"` tag (never WP1's pulsing amber screen-request style), and choice clicks can never approve or deny a pending screen request.

Example when no overlay renderer is connected (`capabilities.desktop.overlayCanvas: false`):
```json request
{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"overlay_clear","arguments":{}}}
```
```json response
{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"{\"supported\":false}"}]}}
```

**Getting a choice back.** A bubble with `choices` (or `show_stop`) reports clicks in one of two ways:
1. **Synchronous (`wait: true`)** — for plain MCP clients that can't receive notifications. The call returns when a choice is clicked, the bubble is dismissed, or `timeout_ms` (default 15000, max 120000) passes:
   ```json
   {"id": "c1", "choice": "Approve", "timed_out": false}
   ```
   On timeout or dismissal `choice` is `null`. Clients MUST treat `null` as *deny*. A waiting call does not hold the `input_lock`.
2. **Asynchronous (`wait: false`, default)** — the call returns immediately; the click arrives as an `overlay.choice` event (§5) to the owning session, if it subscribed to the `overlay` topic.

---

## 5. Events `[0.4]`

Available when `capabilities.desktop.events` is `true`. A session opts in per topic; nothing is sent unasked, so plain MCP clients are unaffected.

### Subscribe
```json request
{"jsonrpc":"2.0","id":7,"method":"desktop/subscribe","params":{"topics":["screen","unknown_topic"]}}
```
```json response
{"jsonrpc":"2.0","id":7,"result":{"topics":["screen"]}}
```
Unknown or backend-unsupported topics are left out of `result.topics`. `desktop/unsubscribe` takes the same params and returns the remaining active topics:
```json request
{"jsonrpc":"2.0","id":8,"method":"desktop/unsubscribe","params":{"topics":["screen"]}}
```
```json response
{"jsonrpc":"2.0","id":8,"result":{"topics":[]}}
```

### Notifications
Server-to-client JSON-RPC notifications (no `id`), interleaved with responses on the same connection:
```json
{"jsonrpc":"2.0","method":"notifications/desktop/event","params":{"topic":"overlay","type":"overlay.choice","id":"c1","choice":"Approve"}}
```

| Topic | Type | Fields | Delivered to | Status |
|---|---|---|---|---|
| `overlay` | `overlay.choice` | `id`, `choice` | owning session | `[0.4]` |
| `overlay` | `overlay.stop` | `id` (panic stop is already engaged) | **all** subscribed sessions | `[0.4]` |
| `overlay` | `overlay.dismissed` | `id` (user clicked `[×]`) | owning session | `[0.4]` |
| `overlay` | `overlay.expired` | `id` (TTL ran out) | owning session | `[0.4]` |
| `window` | `window.opened` / `window.closed` / `window.focused` | `window_id`, `class`, `title`, `workspace` | all subscribed sessions | `[0.4]` (Hyprland, Sway; KDE/GNOME in 0.6) |
| `screen` | `screen.request` | `request_id`, `window_id`, `status`, `note`, optional `lease_ms`, `aborted_at_step`, `results` | owning session | `[0.4]` |
| `screen` | `screen.handover` | `request_id`, `window_id`, `state` (`offered` \| `granted` \| `estimate` \| `ended`), `note`, optional `estimate_s`, `reason` | owning session | `[0.4]` |

Events are best-effort: a slow client whose send buffer is full loses events rather than blocking the daemon, and receives `{"type":"events.dropped","count":N}` once it catches up.

---

## 6. Virtual Screen `[0.5]`

`serve --virtual-screen[=WxH]` runs a headless `sway` with its own runtime directory (`$XDG_RUNTIME_DIR/ldm-screen-<pid>`), D-Bus session and accessibility bus, for as long as the server lives. Sessions on that daemon see `capabilities.desktop.virtualScreen: true`, `backend: "virtual-screen"` and:
- all input goes through `zwlr_virtual_pointer_v1` / `zwp_virtual_keyboard_v1` on that display (never `/dev/uinput`), so the host pointer, focus and clipboard are untouched;
- screenshots, OCR and zoom capture the virtual display only;
- `desktop_launch` is enabled, starting programs on the virtual display;
- the host shows an indicator while the virtual screen is being controlled (ROADMAP safety invariant 3);
- `desktop_request_screen` is refused as not needed (except step requests for `--confirm-before` clicks), and so are canvas items tied to a position (`overlay_text`, `overlay_image`, `overlay_draw`, a bubble anchored elsewhere than `"corner"`), which would draw on the host;
- `linux-desktop-mcp screen view` shows the display in a host window: view only, no socket and no network.

The virtual screen separates displays, not permissions: programs run as the same user with the same files.

---

## 7. Executable Spec `[0.3]`

`tests/protocol_doc.rs` extracts examples from this file and runs them against a test daemon in `cargo test`, so the spec can't drift from the implementation. Fenced blocks tagged `json request` are sent in order; the next `json response` block is compared with the reply (fields with value `"*"` match anything; a string containing `*` is a glob; a string that holds JSON on both sides is compared as JSON). Untagged `json` blocks are illustrative only.
