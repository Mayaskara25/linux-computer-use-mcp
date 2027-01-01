# Safety, Visibility & Handover

All `linux-desktop-mcp` server processes (MCP stdio servers and `serve --socket` daemons) publish live state under `$XDG_RUNTIME_DIR/linux-desktop-mcp/`.

## Core Guardrails

- **No root daemon:** `/dev/uinput` access comes from a seat-local `uaccess` udev rule — never the `input` group.
- **Password fields:** AT-SPI2 snapshots omit password values, and `desktop_get_text` refuses password fields.
- **Read-only mode:** pass `--read-only` to allow inspection/snapshots while blocking all mutating input and focus tools.
- **Workspace confinement:** pass `--allow-workspace <name>` (repeatable, or `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES=9,10`) to refuse input and focus outside allowed workspaces.
- **Lock-screen guard:** mutating input and focus tools are automatically refused while the session is locked (`systemd-logind` `LockedHint`, which GNOME and Plasma set, `hyprlock`, `swaylock`, `gtklock`, or `waylock`). Read-only tools stay available.
- **Strict timeouts:** AT-SPI2 and clipboard calls have strict timeouts so stalled apps cannot hang the server.

## Browser tabs (DevTools)

This is the one place the server uses the network, and only the loopback address `127.0.0.1`: with `--devtools-port`,
`desktop_tab` connects to that port. Without the option it opens no connection and the tool does not exist.

A DevTools port has no password. **Any program running on your computer can use an open port** to read everything in that
browser profile, including cookies and saved sessions, and to control it, whether or not this server runs. So open one
only on a separate profile (`--user-data-dir`), sign in there only to what an agent may use, and close that browser when
you're done.

What turning it on lets an agent do: read the page shown in a window of that browser and click, type and press keys in
it, without the window being in front, with whatever that profile is signed in to. It can't run JavaScript of its own,
read cookies, storage or network traffic, download files or enter an address; following a link or submitting a form
still navigates. Password fields are neither read nor written, the browser's own pages can only be read, and
`--confirm-before`, `--allow-workspace`, `--read-only` and the panic stop apply as to other input. The server only
talks to a port whose listening process is the window's own (or its parent or child), and never follows an address a
page or the port gives it.

## Screen-in-Use Border (`wlr-layer-shell`)

The first observe/control call auto-starts `linux-desktop-mcp overlay`, a click-through 5 px frame across every output (empty input region so it never eats clicks). It is single-instance (`flock`), handles output hot-plug and scaling, and exits 60 s after the last server stops.

Disable with `serve --no-overlay` or `LINUX_DESKTOP_MCP_NO_OVERLAY=1`. GNOME has no `wlr-layer-shell`: there our Shell extension draws the border and the **Allow / Deny** card, and puts the status in the top bar, with **Stop** and **Resume** buttons (**Take back** during a handover). `Super+Shift+Backspace` stops agents from anywhere, also in a fullscreen window, which hides the top bar. It works once an agent has started working. On X11, or on GNOME without the extension, status comes as `notify-send` notifications.

| State | Visual Indicator | When |
| :--- | :--- | :--- |
| `background` | Teal badge (*"AGENT WORKING IN BACKGROUND"*) | Background AT-SPI2 actions or hidden-workspace work — your mouse/keyboard are untouched |
| `observing` | Blue `#3B82F6` border | Snapshots, text reads, or screenshots of a visible window |
| `controlling` | Orange `#F97316` border | Active `/dev/uinput` keyboard/mouse input or focus |
| `asking` | Pulsing amber `#F59E0B` border + **Allow / Deny** card | `desktop_request_screen` waiting for your approval |
| `lease` / `handover` | Solid orange `#F97316` border + countdown or **Take back** button | Approved step lease (moving the mouse aborts) or handover (click **Take back** or press hotkey) |
| thinking | Blue border + blue badge (*"Agent thinking · Cropping the photo"*) | Between two calls of a task on your screen: the agent isn't done yet. After 45 s the badge says how long it has been quiet |
| finished | Green badge (*"Agent finished · Saved out.png"*) + desktop notification | The agent called `desktop_status` with `done: true`: the screen is yours |
| `stopped` | Red `#EF4444` border | Panic-stop is active (even while idle) |
| `idle` | None | No task, or no call for 5 minutes (30 s if the agent has only looked at the screen), or the agent's client disconnected |

The badge text comes from the agent (`desktop_status { "note": "…" }`, one line, 80 characters), else from its last action ("Clicking", "Typing"); typed text and element names never appear. On KWin 6.6+ the border and badges are left out of screenshots and recordings. On Hyprland the agent's own screenshots show the window underneath instead of the badge (`grim` 1.5+).

## Waybar Status Module

```bash
linux-desktop-mcp status                   # idle | background | observing | controlling (kitty) | STOPPED
linux-desktop-mcp status --waybar          # {"text":"🤖","tooltip":"Agent controlling: kitty","class":"controlling"}
linux-desktop-mcp status --waybar --follow # re-prints only on change (250 ms poll)
```

Waybar config (no `interval`, uses `--follow`):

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

## Handover Mode

When an agent working on a hidden workspace needs ongoing real input (e.g., a file picker, multi-step dialog, or canvas editor):

- **Agent asks:** calls `desktop_request_screen` with `mode: "handover"`, `reason`, and `estimate_s`. Click **Hand over** on the overlay card (or **Let it finish** on a step request) to switch to the agent's workspace.
- **User offers:** run `linux-desktop-mcp handover` to open the session-picker card on the overlay and click the session you want to hand over to.
- **Take back anytime:** click **Take back** on the overlay badge or run `linux-desktop-mcp takeback`. Moving the mouse does not end a handover. Every end path (`done: true`, take-back, estimate + 15 s grace, panic stop, screen lock, disconnect, or window close) automatically restores your workspace, focused window, and pointer position. `--confirm-before` still gates Publish/Save/Post clicks during a handover.

## Virtual Screen

With `serve --virtual-screen` the agent works on a hidden screen and never sends input to yours. The badge on your screen still
says so while it works. The panic stop, the lock-screen guard and `--read-only` apply there unchanged, and `--confirm-before`
still asks you. Watch it any time with `linux-desktop-mcp screen view`. It separates screens, not permissions: programs there
run as you and can read and change your files.

In apps without an accessibility tree, `--confirm-before` recognises a button by the text read from the picture. A misread or
icon-only button isn't recognised, so don't rely on it there.

## Terminals

`--terminals` is off by default. Turning it on means **an agent can run commands as you, in your terminals, while they
are not in front**: whatever your shell there can do, including root if a `sudo` is still valid, and on a remote
machine if the terminal is logged into one. It can also read what those screens show. Turn it on only for agents you
would give a shell, and use `--allow-workspace` to limit it to terminals on the workspaces you name.

What stays in place: read-only mode (reading only), panic stop, lock-screen guard, the workspace guard on the window
that shows the pane, the on-screen badge and status, and `desktop_review` (typed text shortened). Enter is held back
when the line matches `--confirm-before`; keys that act inside full-screen programs are not checked, and neither is
what a script or alias runs.

It never types into the terminal that the server or its client runs in, so an agent cannot answer its own permission
prompts there. This is found through process parents and the terminal device. It also never types into a terminal where a
known agent program runs (Claude Code, Codex, Gemini and others, by process name). An agent under another name whose
window is only a front end to a process started elsewhere is not recognised, and a program meaning harm with a
shell already can get around it. It refuses at a password prompt (echo off on this machine; not one behind `ssh`).

## Panic Stop

`linux-desktop-mcp stop` creates a `STOP` file; every mutating tool in every running server immediately fails until you run `linux-desktop-mcp resume`. This is checked between `desktop_batch` actions, on every drag step (releasing held mouse buttons), and every 32 characters of long typing. Read-only tools keep working.

### Recommended Keybindings

```ini
# hyprland.conf
bind = SUPER SHIFT, Escape, exec, linux-desktop-mcp stop
bind = SUPER, H, exec, linux-desktop-mcp handover
bind = SUPER SHIFT, H, exec, linux-desktop-mcp takeback
```

```lua
-- Hyprland (Lua config)
hl.bind(mainMod .. " + SHIFT + Escape", hl.dsp.exec_cmd("linux-desktop-mcp stop"), { description = "Panic-stop desktop agent input" })
```

```ini
# sway
bindsym $mod+Shift+Escape exec linux-desktop-mcp stop
```
