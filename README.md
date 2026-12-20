# linux-desktop-mcp

[![crates.io](https://img.shields.io/crates/v/linux-desktop-mcp.svg)](https://crates.io/crates/linux-desktop-mcp) [![CI](https://github.com/Mayaskara25/linux-computer-use-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/Mayaskara25/linux-computer-use-mcp/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

> The repository is **linux-computer-use-mcp**; the crate, binary and package are named **`linux-desktop-mcp`**.

> Native Computer-Use **MCP server & warm UNIX-socket CLI daemon** for Linux & Wayland (Hyprland, Sway, GNOME, KDE, X11) written in **Rust** — using live **AT-SPI2** accessibility trees + direct **`/dev/uinput`** virtual input, built for **Claude Code**, **Codex**, and **Antigravity**.

## Supported Desktops

| Desktop / Compositor | Status | Screen Capture | Window List & Focus | Input (`/dev/uinput`) |
| :--- | :--- | :--- | :--- | :--- |
| **Hyprland (Wayland)** | ✅ Ready | `grim` (direct P6 PPM) | Direct `.socket.sock` IPC | ✅ Exact `0.00 px` error |
| **Sway / wlroots** | 🧪 Untested | `grim` (direct P6 PPM) | `swaymsg` JSON IPC | ✅ Direct `/dev/uinput` |
| **X11 / Headless Xvfb** | 🧪 Untested | `import` / `scrot` | `wmctrl` + `xdotool` | ✅ Direct `/dev/uinput` |
| **GNOME (Mutter) & KDE (KWin)** | 🚧 Portal | `xdg-desktop-portal` (`zbus`) | ❌ Not yet — PRs welcome (`CONTRIBUTING.md`) | ✅ Direct `/dev/uinput` |

## Install

**From crates.io:**
```bash
cargo install --locked linux-desktop-mcp
```

**Prebuilt binary (x86_64):**
```bash
curl -L https://github.com/Mayaskara25/linux-computer-use-mcp/releases/latest/download/linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz | tar -xz
install -Dm755 linux-desktop-mcp ~/.local/bin/linux-desktop-mcp
```

**Arch Linux:** the AUR package is coming soon (AUR sign-ups are currently paused). Until then, build the same package from this repo:
```bash
git clone https://github.com/Mayaskara25/linux-computer-use-mcp && cd linux-computer-use-mcp/packaging/aur
makepkg -si
```

**Latest from git:** `cargo install --locked --git https://github.com/Mayaskara25/linux-computer-use-mcp`

Then give your desktop session `/dev/uinput` access (one-time; the AUR package installs this rule for you):

```bash
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/70-linux-desktop-mcp.rules
sudo modprobe uinput && sudo udevadm control --reload && sudo udevadm trigger --name-match=uinput
```

and run `linux-desktop-mcp doctor`. `uaccess` grants access only to the user logged in at the seat. Avoid the `input` group: it can read every keyboard and mouse.

## Quick Start (< 60 Seconds)

```bash
cargo build --release
./target/release/linux-desktop-mcp doctor
```

If `/dev/uinput` needs permission, `doctor` prints the exact one-time `udev` rule (zero `sudo` at runtime).

### MCP Client Config (Antigravity / Claude Code / Codex)

```json
{
  "mcpServers": {
    "linux-desktop": {
      "command": "/path/to/linux-desktop-mcp",
      "args": ["serve"]
    }
  }
}
```
*(Pass `"--read-only"` in `args` to allow inspection/snapshots while blocking all clicks and keystrokes. For agents, also pass `"--allow-workspace", "9"` (or set `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES=9`) so input is refused unless the focused window is on that workspace.)*

### Warm UNIX-Socket Daemon Mode (For Bash/CLI-First Agents)

Agents that prefer chaining CLI commands with `&&` can run a persistent local daemon so every CLI call reuses warm Hyprland, AT-SPI2, `/dev/uinput`, and `ElementMap` state (`< 1 ms` RTT, no `120 ms` `uinput` re-init):

```bash
linux-desktop-mcp serve --socket &
linux-desktop-mcp call desktop_snapshot '{"include_screenshot": false}'
linux-desktop-mcp call desktop_press '{"element_id": "e1"}'
```

`call --image-out /tmp/shot.jpg desktop_snapshot '{"include_screenshot": true}'` saves any returned screenshot to a file so CLI agents can open it; the printed line then includes the path.

### Chromium / Electron / Qt accessibility

linux-desktop-mcp sets `org.a11y.Status.IsEnabled = true` on the session bus when it first connects (`linux-desktop-mcp doctor` shows the current value). Apps that were already running, or toolkits that need an explicit opt-in, may still expose no tree:

- Chromium / Electron: launch with `--force-renderer-accessibility` (or `ACCESSIBILITY_ENABLED=1`).
- Qt: launch with `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`.

## MCP Tools

| Tool | Behavior |
| :--- | :--- |
| `desktop_snapshot` | Compact element list with stable IDs (`e17 btn Save`, `e18 in "Search" =hello *`, `e19 chk Wrap ✓ !dis`). IDs survive UI changes within a window. `mode`: `auto` (default; diffs after the first full snapshot) / `full` / `diff`; `root`, `filter {role,name}`, `interactive_only`, `denoise`, `scope: "window"` (open modal dialogs are scoped to by default); `max_tokens` (default 1500, priority-ordered), `max_elements`; `coords` (`@x,y,wxh`, implied by `include_screenshot`), `text_format: "verbose"` for the legacy format; optional Set-of-Mark screenshot (`max_width`, `format`: `jpeg`/`png`, `quality`) |
| `desktop_zoom` | Full-resolution crop of a screen or screenshot region (`x`, `y`, `width`, `height`, optional `coord_space`, nearest-neighbour `scale`: `1`/`2`/`3`, `max_width`, `format`, `quality`); read-only and preserves the stored screenshot `coord_space` |
| `desktop_ocr` | OCR visible text via optional `tesseract` CLI (`window_id`, `region`, `coord_space`, `min_conf` default 60, `max_tokens`); defaults to the focused window and returns compact `o1 "File" @x,y wxh` lines in screen coordinates (read-only; reads whatever is visible on screen) |
| `desktop_get_text` | Full name, Text-interface content and Value of `element_id` or a name `target` (`max_chars`, default 2000); snapshot names are cut to 40 chars |
| `desktop_list_windows` / `desktop_focus` | Window enumeration and focus control |
| `desktop_press` / `desktop_double_click` / `desktop_long_press` | Click by `element_id`, name `target` or `(x, y)` with `left`/`right`/`middle` |
| `desktop_drag` / `desktop_scroll` | Smooth interpolated dragging (`from_target`/`to_target` accepted) and wheel scrolling |
| `desktop_type` / `desktop_hotkey` | US keycodes via `/dev/uinput` + automatic `wl-copy`/`xclip` + `Ctrl+V` Unicode fallback |
| `desktop_batch` | Up to 20 `{tool, args, expect?}` actions in order (`stop_on_error` default true: stops at the first error or unmet `expect` and reports the step, last state, completed steps and the current UI), then one observation |
| `desktop_wait_for` | Poll until a `target` or `window` `appears`/`disappears`, is `enabled`/`focused` or has a `value` (`timeout_ms` default 5000, max 30000); read-only, also usable inside a batch |
| `desktop_wait` | Settle delay for UI transitions |

**Name targets.** Anywhere an `element_id` is accepted (including `from_target`/`to_target` for drag and inside `desktop_batch`) you can pass `target: {"name": "Save", "role": "btn", "nth": 0, "exact": false}`. It is resolved at execution time from a fresh walk of the focused window (an open modal dialog is searched first): role by abbreviation (`btn`, `in`, `cmb`, `mi`, `tab`, `chk`...) or full name, name as a case-insensitive substring unless `exact`, `nth` in document order. No match retries until `timeout_ms` (default 1500, max 10000), then fails listing up to 8 candidates; several matches without `nth` use the first and say so (`matched 3; used first`). In web content, put `expect {target, state:"focused"}` on the click that should focus a field before `desktop_type` (a banner can steal the click; `desktop_type` also warns when nothing editable has focus). Prefer one `desktop_batch` with name targets and `expect` over several turns, e.g. `[{press target{name:"Save As",role:"mi"}, expect{window{title:"Save As"}}}, {type "x.odt"}, {press target{name:"Save",role:"btn"}, expect{target{name:"Save As"},state:"disappears"}}]`.

`desktop_batch` waits `step_delay_ms` (default 60, 0-2000) between actions, which helps slow toolkits (GTK dialogs, Electron) register one step before the next.

Every mutating tool (`desktop_press`, `double_click`, `long_press`, `drag`, `scroll`, `type`, `hotkey`, `focus`) and `desktop_batch` accepts `observe` (`none` / `diff` (default) / `full`) and `settle_ms` (default 150, 0-5000) and appends the resulting snapshot to its result, so no separate snapshot call is needed after an action.

**Vision fallback.** For apps that expose no useful AT-SPI2 tree (canvas apps such as ONLYOFFICE, Java/Swing apps such as Logisim-evolution, or games), combine `desktop_snapshot` (`include_screenshot: true`) with `desktop_zoom` (full-resolution or `2x`/`3x` nearest-neighbour crop without replacing the screenshot `coord_space`) and `desktop_ocr` (optional `tesseract` + `eng` language data; `sudo pacman -S tesseract tesseract-data-eng` on Arch). Note that `desktop_ocr` reads whatever text is visibly rendered on screen (unlike AT-SPI2 snapshots, it cannot distinguish unmasked password fields).

## Quantized Performance ([BENCHMARKS.md](BENCHMARKS.md))

Run `./target/release/linux-desktop-mcp bench` on your own machine to verify:
- **Stripped release binary:** ~3.4 MB (single static-ish Rust binary, zero Python/GI deps)
- **Hyprland IPC (`list_windows` / `desktop_bounds`):** `0.08–0.10 ms` warm (`0.33 ms` over MCP stdio)
- **AT-SPI2 text snapshot over MCP stdio:** `0.63 ms` warm
- **Virtual pointer move (`/dev/uinput`):** `10.3 µs` warm, **`0.00 px` mean & max error** verified against Hyprland `cursorpos`

## Security & Safety

- No root daemon required: `/dev/uinput` access comes from a `uaccess` udev rule (only the user logged in at the seat), not the `input` group.
- Password fields are never read back: snapshots show no value, and `desktop_get_text` refuses their contents.
- `--read-only` flag blocks all mutating input and focus tools for safe testing.
- `--allow-workspace <name>` (**recommended for agents**; repeatable, or `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES=9,10`) refuses input unless the focused window is on an allowed workspace, and `desktop_focus` may only target windows there. Read-only tools are unaffected. Recommended for test runs, e.g. `serve --allow-workspace 9`.
- Lock-screen guard: all mutating input and focus tools are automatically refused while the session is locked (detected via systemd-logind `LockedHint` or a running `hyprlock`/`swaylock`/`gtklock`/`waylock`), while read-only tools stay available.
- All AT-SPI2 and clipboard operations have strict timeouts so stalled apps cannot hang the server.
- Found a vulnerability? Please report it privately; see [SECURITY.md](SECURITY.md).

## Safety & Visibility

You can always tell when an agent is looking at or driving your screen, and stop it instantly.
Every server process (each MCP stdio server and any `serve --socket` daemon) publishes its
state in `$XDG_RUNTIME_DIR/linux-desktop-mcp/` and everything below aggregates across them.

### Screen-in-use border

The first observe/control call auto-starts `linux-desktop-mcp overlay`, a click-through
wlr-layer-shell frame (5 px, every output, empty input region so it never eats clicks):

| State | Shown as | When |
| --- | --- | --- |
| background | teal corner badge "AGENT WORKING IN BACKGROUND", no border | background (AT-SPI) input, any call on a window on a hidden workspace, and calls that read no screen (`desktop_list_windows`, `desktop_cursor`, `desktop_review`, `desktop_wait`): your keyboard and mouse are untouched, keep working |
| observing | blue `#3B82F6` border | `desktop_snapshot` / `desktop_get_text` / screenshots of a window you can see |
| controlling | orange `#F97316` border | real keyboard/mouse input or focus (including auto mode falling back to real input): hands off |
| asking | pulsing amber `#F59E0B` border, amber badge "AGENT WAITING FOR YOUR SCREEN", and an **Allow / Deny** (or **Hand over / Let it finish / Deny**) card | a `desktop_request_screen` call is waiting for you to approve a short screen lease or handover (real uinput input is refused until answered; only the buttons accept clicks) |
| lease / handover | solid orange `#F97316` border + countdown badge ("Agent using your screen: N s") or handover badge ("AGENT HAS THE SCREEN · agent estimates ~N min left") with a clickable **Take back** button | an approved step lease is running (moving the mouse aborts), or a handover is active (moving the mouse does not end it; click **Take back** or press the take-back hotkey anytime) |
| stopped | red `#EF4444` | the panic-stop file exists, even when idle (also denies pending screen requests and aborts any active lease) |
| idle | none | 2 s after the last activity |

The overlay is single-instance (`flock`), exits 60 s after the last server goes away, and handles
output hot-plug and scaled outputs. Disable auto-start with `serve --no-overlay` or
`LINUX_DESKTOP_MCP_NO_OVERLAY=1`. Without wlr-layer-shell (GNOME) or on X11 it falls back to
`notify-send` notifications on idle/controlling transitions. Full-screen screenshots include the
border at the screen edges; the default window-region captures do not (window gaps).

### Status for bars

```
linux-desktop-mcp status            # idle | background | observing | controlling (kitty) | STOPPED
linux-desktop-mcp status --waybar   # {"text":"🤖","tooltip":"Agent controlling: kitty","class":"controlling"}
linux-desktop-mcp status --waybar --follow   # re-prints only on change (250 ms poll)
```

Waybar module (no `interval`, uses `--follow`):

```jsonc
"custom/agent": {
    "exec": "linux-desktop-mcp status --waybar --follow",
    "return-type": "json"
}
```

```css
#custom-agent.background  { color: #0f766e; }
#custom-agent.observing   { color: #3b82f6; }
#custom-agent.controlling { color: #f97316; }
#custom-agent.asking      { color: #f59e0b; }
#custom-agent.lease       { color: #f97316; }
#custom-agent.stopped     { color: #ef4444; }
```

### Handover mode

When an agent working on a hidden workspace needs ongoing real input (a web editor ignoring accessibility actions, a file picker, a multi-step dialog), either side can start a **handover**:

- **Agent asks:** `desktop_request_screen` with `mode: "handover"`, `reason`, and `estimate_s` (no fixed cap; the agent updates `estimate_s` as it works, with a 15 s grace if an estimate passes). Click **Hand over** on the overlay card (or **Let it finish** on a step request) to switch the screen to the agent's workspace while keeping its window in place.
- **User offers:** run `linux-desktop-mcp handover` to open the session-picker card on the overlay and click the agent session you want to hand over to (the command itself never grants — only the overlay click does).
- **Take back anytime:** click the **Take back** button on the badge or run `linux-desktop-mcp takeback` (safe to bind to a key; it only ends handovers). Moving the mouse does not end a handover. Every end path (`done: true`, take-back, estimate + 15 s grace, panic stop, screen lock, disconnect, or window close) restores your workspace, focused window, and pointer position. `--confirm-before` still gates Publish/Save/Post clicks during a handover.

Bind handover and take-back to keys in Hyprland (`hyprland.conf`):

```ini
bind = SUPER, H, exec, linux-desktop-mcp handover
bind = SUPER SHIFT, H, exec, linux-desktop-mcp takeback
```

### Panic stop

`linux-desktop-mcp stop` creates a `STOP` file; every mutating tool in every process then fails
with `Input blocked: panic stop is active (run `linux-desktop-mcp resume`)`. This covers each
action in `desktop_batch`, each drag step, and long typed text (checked every 32 characters); a
stop mid-drag still releases the mouse button. Read-only tools keep working.
`linux-desktop-mcp resume` lifts it. `linux-desktop-mcp doctor` reports overlay support, whether
the overlay is running and the stop state.

Bind it to a key:

```lua
-- Hyprland (Lua config)
hl.bind(mainMod .. " + SHIFT + Escape", hl.dsp.exec_cmd("linux-desktop-mcp stop"), { description = "Panic-stop desktop agent input" })
```

```
# hyprland.conf
bind = SUPER SHIFT, Escape, exec, linux-desktop-mcp stop
# sway
bindsym $mod+Shift+Escape exec linux-desktop-mcp stop
```

## Tested with

Agents: Claude Code and Antigravity (Gemini). Apps, on Hyprland:

- GTK3 and GTK4 apps (nautilus, gnome-text-editor, GTK file dialogs): accessibility tree, element IDs.
- Firefox: accessibility tree (web forms, values, static text).
- Qt (VLC, Qt5 under XWayland): works with `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1` set for the app, including child dialogs.
- Chromium and Chrome: work when started with `--force-renderer-accessibility`.
- ONLYOFFICE Desktop Editors: canvas needs vision (screenshots and coordinates); its native GTK file dialogs expose a tree.
- Logisim-evolution: vision only.

Other compositors and toolkits (Sway, X11, GNOME, KDE, Electron) are implemented but not tested; see [docs/TESTING.md](docs/TESTING.md) for the test plan and known issues.

## Project Docs

- **[CHANGELOG.md](CHANGELOG.md)** — Release notes.
- **[BENCHMARKS.md](BENCHMARKS.md)** — Quantized latency, accuracy, payload, and footprint ledger across phases.
- **[CONTRIBUTING.md](CONTRIBUTING.md)** — Add a new compositor backend in ~60 lines.
- **[docs/TESTING.md](docs/TESTING.md)** — Live test plan: app matrix, test cases, results template and a copy-paste agent prompt.

## License

MIT — see [LICENSE](LICENSE).
