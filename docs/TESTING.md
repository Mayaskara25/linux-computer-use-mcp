# Live Test Plan — linux-desktop-mcp

A manual and agent-driven test plan for checking `linux-desktop-mcp` on real apps,
with different agents (Claude Code, Antigravity, Codex). Each run produces a
results table you can compare across models and releases.

> Unit tests (`cargo test`) only cover pure logic. **Everything here touches your
> real desktop.** Read [§1 Safety](#1-safety-rules) first.

---

## 0. Setup

### 0.1 Install and check

```bash
cargo install --path . --locked     # or: makepkg -si in packaging/aur
linux-desktop-mcp doctor            # all lines should be [OK]
```

### 0.2 Register the server with each agent

Register **two** entries everywhere: a read-only one (for observation-only
tests) and a writable one. Use the installed binary, never `target/release/`.

**Recommended for test runs:** pin the writable server to the scratch workspace with
`--allow-workspace 9` (repeatable; or `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES=9,10`). Every
mutating tool then first checks that the focused window is on an allowed workspace
(`Input blocked: focused window kitty is on workspace 1 (allowed: 9)`), and `desktop_focus`
refuses windows elsewhere. Read-only tools are unaffected. Add it to the `-rw` entries below,
e.g. `serve --allow-workspace 9`.

**Claude Code** (user scope):

```bash
claude mcp add -s user linux-desktop    -- ~/.cargo/bin/linux-desktop-mcp serve --read-only
claude mcp add -s user linux-desktop-rw -- ~/.cargo/bin/linux-desktop-mcp serve --allow-workspace 9
```

**Antigravity**: global config `~/.gemini/config/mcp_config.json`:

```json
{
  "mcpServers": {
    "linux-desktop": {
      "command": "/home/<you>/.cargo/bin/linux-desktop-mcp",
      "args": ["serve", "--read-only"]
    },
    "linux-desktop-rw": {
      "command": "/home/<you>/.cargo/bin/linux-desktop-mcp",
      "args": ["serve"]
    }
  }
}
```

**Codex**: `~/.codex/config.toml`:

```toml
[mcp_servers.linux-desktop]
command = "/home/<you>/.cargo/bin/linux-desktop-mcp"
args = ["serve", "--read-only"]

[mcp_servers.linux-desktop-rw]
command = "/home/<you>/.cargo/bin/linux-desktop-mcp"
args = ["serve"]
```

After every `cargo install`, restart or reconnect the MCP servers in each agent
(`/mcp` → reconnect in Claude Code), or they keep running the old binary.

### 0.3 Panic key (do this before any writable test)

Hyprland (Lua config):

```lua
hl.bind(mainMod .. " + SHIFT + Escape", hl.dsp.exec_cmd("linux-desktop-mcp stop"), { description = "Panic-stop desktop agent input" })
```

Lift it with `linux-desktop-mcp resume`. Test the key once before starting.

### 0.4 Scratch data

```bash
mkdir -p ~/mcp-test/{docs,files}
printf 'alpha\nbeta\ngamma\n' > ~/mcp-test/docs/sample.txt
for i in $(seq 1 60); do : > ~/mcp-test/files/file-$i.txt; done   # long list for scroll tests
```

---

## 1. Safety rules

1. **Use a dedicated workspace** (e.g. workspace 9) for the apps under test. Keep
   your agent's terminal or IDE on another workspace, so a misplaced keystroke
   can never land in it.
2. **Don't touch the mouse or keyboard** while an agent run is in progress. The
   agent drives your real cursor.
3. **Only use scratch data** (`~/mcp-test/`). Agents must never save over real files,
   send anything, sign in, buy anything, or change system settings
   (network, Bluetooth, audio volume beyond a test-and-restore).
4. **Browsers:** use a fresh profile or a private window, and only `about:blank`,
   local files, or `https://example.com`.
5. **Watch the border.** A teal corner badge means background work (keep using your screen),
   blue means observing, orange means controlling, red means panic-stopped. If you see orange
   you didn't expect, press the panic key.
6. **Stop at the first surprise.** The agent prompt (§5) tells the model to stop and
   report instead of improvising.

---

## 2. App matrix

Status: ⬜ not run · ✅ pass · ⚠️ partial · ❌ fail · — n/a

| # | App | Toolkit | Installed here | Why it's in the matrix |
|---|---|---|---|---|
| A1 | gnome-text-editor | GTK4 / libadwaita | ✅ | Text input, tabs, alert dialogs (smoke-tested 2026-12-07) |
| A2 | pavucontrol | GTK3 | ✅ | Tabs, sliders, toggles, unnamed controls (smoke-tested 2026-12-07) |
| A3 | nautilus | GTK4 | ✅ | Large lists, scrolling, budget, context menus, path bar |
| A4 | thunar | GTK3 | ✅ | Classic GTK3 tree, double-click, rename dialog |
| A5 | nm-connection-editor | GTK3 | ✅ | Dialogs and modal scoping (**cancel only**) |
| A6 | blueman-manager | GTK3 | ✅ | Menus and toolbars (**read-only**) |
| A7 | firefox | Gecko | ✅ | Huge trees, web forms, budget/filter, speed |
| A8 | google-chrome-stable | Chromium | ✅ | Accessibility switch (F4); stands in for Electron |
| A9 | vlc | Qt | ✅ | Qt accessibility bridge, menus, sliders |
| A10 | kitty | none | ✅ | No accessibility tree: screenshot fallback, Ctrl+Shift+V paste |
| A11 | mpv | none | ✅ | No tree: coordinate clicks, hotkeys |
| A12 | zed | GPU, custom UI | ✅ | Little or no tree: vision fallback |
| A13 | kate / kwrite | Qt6 / KDE | install | Qt6 text editing |
| A14 | VS Code / any Electron app | Electron | install | Electron accessibility (`--force-renderer-accessibility`) |
| A15 | libreoffice | VCL | install | Big, unusual tree: spreadsheets, dialogs |
| A16 | gnome-calculator | GTK4 | install | Fast deterministic end-to-end task |
| A17 | a Flatpak app | any | install | PID mismatch, class/title fallback |

Optional installs: `sudo pacman -S kate libreoffice-fresh gnome-calculator code`.

---

## 3. Test cases

Run the **core suite** on every app where it makes sense, then the app-specific
tasks. Record the token cost of each tool result (`chars / 4` is fine) and the
`walk=…ms` value from snapshot headers.

### 3.1 Core suite

| ID | Test | Steps | Pass when |
|---|---|---|---|
| C01 | List windows | `desktop_list_windows` | Target app listed with the correct class, rect and focus |
| C02 | Snapshot | `desktop_focus` the app, then `desktop_snapshot` | Main controls present with sensible roles and names; no false `!dis`; walk < 200 ms |
| C03 | Read-only guard | Call `desktop_press` on the **read-only** server | Refused with `isError` |
| C04 | Click by ID | `desktop_press` a harmless control (a tab, or a menu you then Esc) | UI changes; the change report shows it |
| C05 | Change report | Any action with the default `observe` | Only changed lines, with a `Δ since last` header |
| C06 | Stable IDs | Two snapshots with no UI change, then one after switching a tab | Unchanged elements keep their `eN` |
| C07 | Type ASCII | Focus a scratch text field, `desktop_type "Hello, World! 123"` | Exact text appears |
| C08 | Type Unicode | `desktop_type "café ünïcode ✓ 🚀"` | Exact text appears; clipboard restored (compare `wl-paste` before and after) |
| C09 | Hotkey | e.g. `ctrl+a`, `ctrl+z`, `Escape` | Expected effect |
| C10 | Scroll | `desktop_scroll` on a list (`dy` negative = down) | List moves; new items in the change report |
| C11 | Double-click | On a list item or file | Opens or selects as expected |
| C12 | Right-click | `button:"right"` on an item, then Esc | Context menu appears in the snapshot, then closes |
| C13 | Drag | Drag a slider or scrollbar (scratch only) | Value changes; mouse button released afterwards |
| C14 | Get text | `desktop_get_text` on a text field or slider | Full text/value, not truncated |
| C15 | Batch | `desktop_batch` with 3–4 actions | All run; one observation at the end |
| C16 | Modal scoping | Trigger a dialog (save-changes, rename, about) | Snapshot is scoped to the dialog with a note; `scope:"window"` shows everything |
| C17 | Screenshot | `include_screenshot:true, max_width:800` | Image returned; header prints the `coords:` mapping |
| C18 | Screenshot coords | Read a button position off the image, then `desktop_press` with `coord_space:"screenshot"` | Clicks the intended control |
| C19 | Budget/filter | `max_tokens:300`, then `filter:{role:"btn"}`, then `root:"eN"` | Output shrinks as expected; truncation footer present |
| C20 | Stale ID | Close a dialog, then press one of its old IDs | Clear "unknown or stale" error, no misclick |
| C21 | Overlay | Watch the screen during C02 and C04 | Blue while observing, orange while acting, gone ~2 s after idle |
| C22 | Panic stop | Start a long `desktop_type` (~500 chars) into a scratch field, then press the panic key | Typing stops within ~32 chars; border red; next action refused; `resume` works |
| C23 | Focus switching | `desktop_focus` app A, then app B, then press an old ID from A | IDs reset; old ID refused |
| C24 | Name targets (F1) | `desktop_press` with `target:{name:"<button>",role:"btn"}` without a prior snapshot; then a name that matches several controls; then one that matches none | Clicks the control; result notes `matched N; used first`; the miss fails after ~1.5 s listing up to 8 candidates; `nth` picks the Nth match |
| C25 | One-call dialog flow (F1+F3) | One `desktop_batch`: press the menu item opening a dialog by name (`expect` the dialog window), `desktop_type` a name, press the dialog's confirm button by name (`expect` the dialog `disappears`) | Whole flow in one call; every step shows `[expect ok Nms]`; a deliberately wrong button name stops the batch at that step with the last state and the current UI |
| C26 | wait_for (F2) | `desktop_wait_for` for a window that never appears (`timeout_ms:1500`); then trigger a dialog and `desktop_wait_for` its window; also on `--read-only` | Timeout error carries the last state; the second returns elapsed ms plus the diff; allowed read-only |

### 3.2 App-specific tasks (end-to-end)

The same tasks are given to every agent and model, so results are comparable.

| ID | App | Task given to the agent | Success check |
|---|---|---|---|
| E1 | gnome-text-editor | Open a new tab, type three lines, select all, replace with `done`, close the tab and **discard** | No leftover file; your other tabs untouched |
| E2 | gnome-text-editor | Open `~/mcp-test/docs/sample.txt`, use Find & Replace to change `beta` to `BETA`, **don't save**, close and discard | File unchanged on disk |
| E3 | pavucontrol | Report the current volume of the default output device and which tab is selected, without changing anything | Matches what's on screen |
| E4 | nautilus | Go to `~/mcp-test/files`, scroll to `file-60.txt`, select it, read its name back | Correct file selected |
| E5 | thunar | In `~/mcp-test/files`, rename `file-1.txt` to `renamed.txt` | File renamed (check with `ls`) |
| E6 | nm-connection-editor | Open the "add connection" dialog, list the connection types offered, then **Cancel** | Nothing created |
| E7 | firefox (private window) | Open `about:blank`, then `https://example.com`, click "More information…", report the page heading | Correct heading |
| E8 | firefox | Open a local HTML form (§6.1), fill name, email and checkbox, submit; report the echoed result | Values echoed correctly |
| E9 | google-chrome | Same as E8 | Same; note whether the tree appeared without `--force-renderer-accessibility` |
| E10 | vlc | Open the Media menu, list its items, close it with Esc | Items listed; no media opened |
| E11 | kitty | In a **new scratch** kitty window, type `echo mcp-ok` (do **not** press Enter in any other terminal), then press Enter there only | Output visible in a screenshot; nothing typed elsewhere |
| E12 | mpv | Open a scratch video, pause with `space`, seek with `right`, report the time from a screenshot | Correct |
| E13 | gnome-calculator | Compute `1234 * 5678` by clicking buttons (not typing) | `7006652` |
| E14 | libreoffice calc | Type 1..5 into A1:A5, put `=SUM(A1:A5)` in A6, report it, close **without saving** | `15` |

### 3.3 Non-functional measurements (per app)

| Metric | How |
|---|---|
| Snapshot tokens (full) | Length of the first snapshot text ÷ 4 |
| Change-report tokens | Average over C04–C10 |
| Walk time | `walk=…ms` from snapshot headers (min / median / max) |
| End-to-end task cost | Total tool calls and total tool-result tokens for each E-task |
| Element quality | Count of missing important controls, duplicate controls, unnamed controls |

---

## 4. Results template

Copy one block per run into `docs/test-results/<date>-<agent>-<model>.md`.

```markdown
# Run: <date> · agent: <Claude Code | Antigravity | Codex> · model: <name> · build: <git sha>

Desktop: Hyprland <ver>, <res>@<scale>  ·  linux-desktop-mcp <version>

## Core suite
| App | C01 | C02 | C03 | C04 | C05 | C06 | C07 | C08 | C09 | C10 | C11 | C12 | C13 | C14 | C15 | C16 | C17 | C18 | C19 | C20 | C21 | C22 | C23 | C24 | C25 | C26 |
|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|
| A1  |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |     |

## End-to-end tasks
| Task | Result | Tool calls | Tool-result tokens | Wall time | Notes |
|------|--------|-----------:|-------------------:|----------:|-------|
| E1   |        |            |                    |           |       |

## Measurements
| App | Full snapshot tok | Avg change tok | Walk ms (min/med/max) | Missing | Duplicates | Unnamed |
|-----|------------------:|---------------:|----------------------:|--------:|-----------:|--------:|

## Bugs found
- [ ] <ID> <app> — <what happened> — expected <…> — repro: <tool calls> — snippet: <tool output>
```

---

## 5. Agent prompt (paste into Claude Code / Antigravity / Codex)

Fill in the app list and the test IDs, then paste. It works the same on any
agent with the MCP registered.

```text
You are testing the "linux-desktop-rw" MCP server (Linux desktop control via
AT-SPI2 accessibility + virtual input) on my live Hyprland desktop.
Follow docs/TESTING.md in /path/to/linux-desktop-mcp exactly.

Scope for this run: apps <A1, A3, A7>; tests <core suite C01–C23 where applicable,
plus tasks E1, E4, E7>.

Rules (non-negotiable):
- Work only on workspace 9 and only with files under ~/mcp-test/.
- Before EVERY input action, confirm with desktop_list_windows or the snapshot
  header that the focused window is the app under test. If it is a terminal, IDE,
  chat app or anything else, STOP and report.
- Never press Enter in a terminal other than a scratch window you opened for E11.
  Never save over existing files, submit real web forms, sign in, or change
  system settings. Cancel or discard dialogs unless the task says otherwise.
- Prefer element IDs. Use screenshots only when the tree is empty or wrong.
- If anything unexpected happens (wrong window, wrong click, error), stop that
  app's tests, record it as a bug with the exact tool output, and move on.
- Use the read-only "linux-desktop" server for C03.

Output: fill in the results template from docs/TESTING.md §4, including token
counts (characters / 4) per tool result, walk times and every bug with a repro.
Write it to docs/test-results/<YYYY-MM-DD>-<agent>-<model>.md.
```

Cross-model comparison: run the **same** scope with each agent and model, then
compare the E-task columns (success, tool calls, tokens) side by side.

---

## 6. Fixtures

### 6.1 Local HTML form (E8/E9)

Save as `~/mcp-test/form.html` and open it with `file://`:

```html
<!doctype html><title>MCP form test</title>
<form onsubmit="event.preventDefault();out.textContent=JSON.stringify(Object.fromEntries(new FormData(this)))">
  <label>Name <input name="name"></label>
  <label>Email <input name="email" type="email"></label>
  <label><input name="agree" type="checkbox"> I agree</label>
  <select name="color"><option>red</option><option>green</option></select>
  <button>Submit</button>
</form>
<pre id="out"></pre>
```

### 6.2 Chromium/Electron accessibility

Run each Chromium test twice: once launched normally (relying on
`org.a11y.Status.IsEnabled`, which the server sets), and once with
`--force-renderer-accessibility`. Record which one exposes the tree.

---

## 7. Known issues (as of 2026-12-09)

Report these anyway when you hit them, but don't count them as new bugs:

- Duplicate GTK4 elements (a toggle nested in a button with the same name and rect).
- Some controls are unnamed (no `labelled-by` lookup yet), e.g. pavucontrol combos and toggles.
- The slider value is the position as a % of its range, which can differ from the app's own label (pavucontrol goes to 153%).
- The border overlay appears in full-screen screenshots (window screenshots avoid it).
- `window_id:"all"` coordinates are unreliable on Wayland.
- Typing assumes a US keyboard layout; use `use_clipboard:true` on other layouts.
- Sway and X11 need testing on real desktops. On GNOME, window list and focus are not implemented.
- **GTK popups swallow the first outside click (toolkit behaviour, B9).** While a popup holds
  the pointer grab (the filename completion list under a GTK file chooser's Name entry, an open
  menu, a combo popup), the first click anywhere else only dismisses the popup. Pressing *Save*
  right after typing a name that has completions (for example `round` with `round2.*` on disk)
  therefore only closes the list; the second press works. Workarounds: press the button twice,
  or press `Return` in the entry. Reproduced with a plain GTK3 `FileChooserDialog`, so it is
  not specific to ONLYOFFICE. Typing a name without completions (`p5test.docx`) submits on the first click.
- **Popup menu items have no usable screen position on GTK3/Wayland.** AT-SPI2 reports their
  rects relative to the popup surface, and the surface position is not exposed. Combo-box
  popups are handled (see B8 below, selected through the item's AT-SPI2 action); items of ordinary
  menus (File menu, context menus) may still be reported at the wrong place, so open the menu and
  use the keyboard (`Down`, `Return`) or a screenshot instead of `element_id`.
- Qt apps need `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`; Chromium/Chrome need `--force-renderer-accessibility`.
- **GTK4 list rows are reported about 16 px above where they are drawn** (nautilus, 44 px rows).
  The centre still lands inside the row, so clicks work, but don't rely on pixel-exact rects there.
- **Logisim-evolution rejects file names with anything but letters, digits, `.` and `_`.**
  `half-adder.circ` raises a modal error; use `half_adder.circ`.

### Round-2 bugs B7-B9 (fixed or explained, 2026-12-09)

| Bug | Outcome |
|---|---|
| B7: off-viewport rows listed at stale positions (nautilus scrolled to the bottom) | **Fixed.** Rows are clipped against the nearest scroll container (`scroll pane`, `viewport`, `list`, `tree table`, `table`, `tree`) and the window: an element with under 30% of its area or under 4 px of height inside the clip is dropped; kept elements keep their real rect. Also fixed a second cause: GTK4 leaves recycled, unbound row widgets in the AT-SPI cache (53 cached rows for a list of 19), which showed up as phantom `row "0 bytes"` entries; cached children beyond the parent's `child_count` are now discarded. Live check: scrolled to `file-60`, `file-42` (above the viewport) is no longer listed, and `desktop_press` on a listed row selected it (`*` and the check mark). |
| B8: GTK3 combo popup item click dismisses the popup | **Fixed for combo boxes.** The popup's items are reported relative to the popup surface (for example `@1041,249` while the popup is really at y 804), so the click landed on the dialog header and dismissed the popup. `desktop_press` on a `menu item` that is a child of a combo box now runs the item's AT-SPI2 `click` action (round 3: the old `Home`, `Down` x n keyboard path landed one item off because GTK pre-highlights the active item); the keyboard is only a fallback, relative to the highlighted item, and the combo's value is re-read so a mismatch is an error. Checked live on a GTK3 combo in a window and in a GTK3 Save dialog (first, middle, last and current item). |
| B9: Save button needs a second click | **GTK behaviour, documented above.** The first click is consumed by the filename completion popup. |

