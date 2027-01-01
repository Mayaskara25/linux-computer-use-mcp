# Advanced Setup & Daemon Mode

## Installation Options

**From crates.io:**
```bash
cargo install --locked linux-desktop-mcp
```
If it stops with "No space left on device" or "Disk quota exceeded", `/tmp` is too small for the build. Build on another disk:
`CARGO_TARGET_DIR=~/.cache/ldm-build cargo install --locked linux-desktop-mcp`.

**Prebuilt binary (`x86_64`):**
```bash
mkdir -p ~/.local/bin
curl -fLO https://github.com/Mayaskara25/linux-computer-use-mcp/releases/latest/download/linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz &&
  tar -xzf linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/bin

# optional: check the download
curl -fLO https://github.com/Mayaskara25/linux-computer-use-mcp/releases/latest/download/linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz.sha256 && sha256sum -c linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz.sha256
```

**Arch Linux (local `PKGBUILD`; AUR coming once sign-ups reopen):**
```bash
git clone https://github.com/Mayaskara25/linux-computer-use-mcp && cd linux-computer-use-mcp/packaging/aur
makepkg -si
```

**Latest from git:**
```bash
cargo install --locked --git https://github.com/Mayaskara25/linux-computer-use-mcp
```

## One-Time `/dev/uinput` Rule

Grant your seat-local desktop session `/dev/uinput` access without a root daemon or the `input` group (the Arch package installs this automatically):

```bash
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/70-linux-desktop-mcp.rules
sudo modprobe uinput && sudo udevadm control --reload && sudo udevadm trigger --name-match=uinput
```

Verify your environment with `linux-desktop-mcp doctor`.

## Recommended MCP Client Flags

```json
{
  "mcpServers": {
    "linux-desktop": {
      "command": "linux-desktop-mcp",
      "args": ["serve", "--allow-workspace", "9"]
    }
  }
}
```

- `--read-only`: allow inspection/snapshots while blocking all clicks and keystrokes.
- `--allow-workspace <name>` (or `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES=9`): refuse mutating input unless the focused window is on that workspace.

## Virtual Screen

```json
"args": ["serve", "--virtual-screen"]
```

The agent gets a hidden screen of its own (default 1280x800, e.g. `--virtual-screen=1600x1000`) instead of your desktop. It
opens apps there with `desktop_launch`; your pointer, keyboard focus and clipboard stay yours, and it can't see your
windows. Needs `sway` installed (`sudo pacman -S sway` or `sudo apt install sway`); you don't have to run it, and any
Wayland or X11 desktop will do as host. X11 apps need `xorg-xwayland` as well. `/dev/uinput` isn't used.

- `linux-desktop-mcp screen view` shows the agent's screen in a window (view only, no network). `screen list` lists
  the running ones, and `screen launch -- <program> [args]` opens something on it for the agent.
- The screen and everything on it closes when the server ends. Every MCP client that starts its own server gets its own
  screen (about 120 MB plus the apps).
- **It is not a sandbox.** Programs run as you, with your files and logins. An app that restores its last session does so
  there too: a text editor may open your unsaved draft.
- A browser that is already running on your desktop locks its profile. Give the agent another one:
  `firefox --no-remote --profile <folder> <url>`, or `chromium --user-data-dir=<folder> --force-renderer-accessibility <url>`.
- `--allow-workspace` can't be combined with it: that guard is for your own desktop.

You can configure both, under two names, and let the agent choose: one server for your desktop and one with a virtual screen.

## Agent Skill

[`skills/linux-desktop/SKILL.md`](../skills/linux-desktop/SKILL.md) teaches an agent to work in few turns: one snapshot, one
batch, name targets, and what to do when a step is refused. It is built into the binary, so it matches the tools
you have installed.

```bash
linux-desktop-mcp skill --install               # into ~/.claude/skills and ~/.agents/skills, whichever exist
linux-desktop-mcp skill --install --dir <path>  # into another skills folder
linux-desktop-mcp skill                         # print it
```

Run it again after updating. If you edited the installed file, your version is kept as `SKILL.md.bak`.

## Warm UNIX-Socket Daemon Mode (CLI-First Agents)

Agents that prefer chaining CLI commands can run a persistent local daemon so every call reuses warm Hyprland, AT-SPI2, `/dev/uinput`, and `ElementMap` state (`< 1 ms` RTT, avoiding `120 ms` `uinput` re-init):

```bash
linux-desktop-mcp serve --socket &
linux-desktop-mcp call desktop_snapshot '{"include_screenshot": false}'
linux-desktop-mcp call desktop_press '{"target": {"name": "Save", "role": "btn"}}'
```

Pass `--image-out /tmp/shot.jpg` to `call` to save returned screenshots to a file.

## GTK3 accessibility

If GTK3 controls are missing despite a working accessibility bus, check whether the target app inherited `NO_AT_BRIDGE=1`. Exit the app and relaunch it with `env -u NO_AT_BRIDGE <app>`. Changing only the MCP server environment leaves existing apps unaffected.

## Chromium / Electron / Qt Accessibility

`linux-desktop-mcp` sets `org.a11y.Status.IsEnabled = true` on the session bus on connect (`linux-desktop-mcp doctor` shows the current value). Apps that were already running or need explicit opt-in:

- **Chromium / Electron:** launch with `--force-renderer-accessibility` (or `ACCESSIBILITY_ENABLED=1`)
- **Qt:** launch with `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`

## Ferron (Wayland)

Start the server from a Ferron terminal. It detects `ferron` in `XDG_CURRENT_DESKTOP` and reads the compositor socket from `NIRI_SOCKET`. Install `grim` for screenshots. The usual input and accessibility setup above applies.

```sh
linux-desktop-mcp doctor
linux-desktop-mcp windows --json
linux-desktop-mcp screenshot --region 0,0,100,100
```

If the commands work in a terminal but the user service cannot connect, run
`systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP NIRI_SOCKET`
from that terminal and restart the service. The socket path can change at login.

Use the workspace label printed by `windows` (for example `id:42`) for workspace restrictions. These IDs distinguish same-numbered workspaces on different monitors during the session. Ferron can move a window between workspaces without following it. The separate `desktop_window` tool for absolute position and size is unsupported on Ferron.

## KDE Plasma (Wayland)

`linux-desktop-mcp` includes a native **KWin 6** backend (`src/backends/kde.rs`) using KWin scripting over D-Bus (`org.kde.KWin /Scripting`), `org.kde.KWin.ScreenShot2` (with fallback to `xdg-desktop-portal` when unauthorized or unavailable), and `org.kde.kglobalaccel` for live compositor shortcut confinement during handovers.

- **Virtual desktops:** `WindowInfo.workspace` uses 1-based virtual desktop numbers (`"1"`, `"2"`, …), so `--allow-workspace 2` works directly. Windows pinned to all desktops (or with no assigned desktop) report `"all"`, and windows spanning multiple desktops report comma-separated numbers (e.g. `"1,2"`), so a single-desktop allowlist safely refuses them.
- **ScreenShot2 authorization:** older KWin 6 releases require an installed `.desktop` file declaring `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2`. The AUR package installs `packaging/desktop/linux-desktop-mcp.desktop` into `/usr/share/applications/`; for `cargo install`, `linux-desktop-mcp setup` writes one for your binary to `~/.local/share/applications/`. KWin 6.8.4+ allows `ScreenShot2` directly without the `.desktop` check.
- **Panic stop and take back:** Plasma binds no key for them. In System Settings > Keyboard > Shortcuts > Add New > Command or Script, add `linux-desktop-mcp stop` (e.g. Meta+Shift+Esc) and `linux-desktop-mcp takeback` (e.g. Meta+Shift+H).
- **Screen lock:** Plasma locks after 5 idle minutes by default, and input is refused while locked. For long unattended runs, raise the time in System Settings > Screen Locking.
- **Fallback:** if `org.kde.KWin /Scripting` is unreachable, the server falls back to `kde-portal` (screenshots only, no window list or focus) and `linux-desktop-mcp doctor` reports a warning. Real capture errors (invalid region, timeouts, cancelled, truncated buffers) are never masked by the portal fallback.
- **Qt accessibility:** set `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1` in your Plasma environment for Qt5/Qt6 apps if trees appear empty.
- **Shortcuts:** during a handover, active shortcuts from all KGlobalAccel components (including inactive `.desktop` launchers like Konsole's `Ctrl+Alt+T`) are enforced on top of the static safety denylist, failing closed if KGlobalAccel cannot be queried.

## GNOME (Wayland)

GNOME lets no outside program list or focus windows, so this needs a small Shell extension (`extension/gnome`, no network, no settings):

```bash
linux-desktop-mcp setup     # installs and enables the extension for your user, and the daemon
# log out and back in: GNOME loads new extensions only at login
linux-desktop-mcp doctor    # "GNOME Shell extension: ... active"
```

- **Workspaces** are numbered from 1 (`--allow-workspace 2`). Windows on all workspaces report `"all"` and are refused by the guard. With GNOME's default "workspaces on primary display only", that includes every window on a second screen.
- **Screenshots** go through the desktop portal. GNOME asks once for permission.
- **Border and status:** the extension draws the border and shows what the agent does in the top bar, with a Stop button. `Super+Shift+Backspace` is the panic stop once an agent has started working. After an update, run `setup` again and log out and in.
- **Requests to use the screen** show a card with Allow and Deny in the top right corner. Without the extension, or with one from 0.6.0, they come as a notification (needs `notify-send`).
- **No canvas yet** (`overlay_*`).
- **Take back:** add `linux-desktop-mcp takeback` (e.g. Super+Shift+H) in Settings > Keyboard > View and Customize Shortcuts > Custom Shortcuts.
- **Without the extension** you still get screenshots and background input on apps found through accessibility, but no window list or focus.
- **When the extension stops** (screen locked, or turned off), window calls fail instead of reporting an empty desktop.
- **Access:** any program in your session can call the extension, as with other window-control extensions. Flatpak apps can't, unless they were given access to `org.gnome.Shell`.
- **Versions:** the extension declares GNOME 45-51; only 51 is tested.

## Tested Apps (Hyprland)

- **GTK3 / GTK4** (`nautilus`, `gnome-text-editor`, GTK file dialogs): full AT-SPI2 tree
- **Firefox:** AT-SPI2 tree (web forms, values, static text)
- **Qt** (VLC, Qt5 under XWayland): AT-SPI2 tree with `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`
- **Chromium / Chrome:** AT-SPI2 tree with `--force-renderer-accessibility`
- **ONLYOFFICE Desktop Editors:** vision fallback for canvas; AT-SPI2 tree for native GTK dialogs
- **Logisim-evolution:** vision fallback

## Where the status badge goes

The badge chooses its own place when it first appears and keeps it while the screen's layout stays the same. On
Hyprland it reads the bars, panels and window gap: with a gap (`gaps_out`) of 18 px or more it sits inside the gap
and covers nothing; with less, it sits at the edge, lets clicks through and fades under the pointer. If another
panel or a notification shows up in its place, it moves once and stays there. On other desktops it is at the top
middle.

`linux-desktop-mcp badge top-left` fixes the place (`top`, `bottom`, `top-left`, `top-right`, `bottom-left`,
`bottom-right`); `linux-desktop-mcp badge auto` lets it choose again; without a value it prints the setting.
