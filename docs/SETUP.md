# Advanced Setup & Daemon Mode

## Installation Options

**From crates.io:**
```bash
cargo install --locked linux-desktop-mcp
```

**Prebuilt binary (`x86_64`):**
```bash
curl -L https://github.com/Mayaskara25/linux-computer-use-mcp/releases/latest/download/linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz | tar -xz
install -Dm755 linux-desktop-mcp ~/.local/bin/linux-desktop-mcp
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

## Warm UNIX-Socket Daemon Mode (CLI-First Agents)

Agents that prefer chaining CLI commands can run a persistent local daemon so every call reuses warm Hyprland, AT-SPI2, `/dev/uinput`, and `ElementMap` state (`< 1 ms` RTT, avoiding `120 ms` `uinput` re-init):

```bash
linux-desktop-mcp serve --socket &
linux-desktop-mcp call desktop_snapshot '{"include_screenshot": false}'
linux-desktop-mcp call desktop_press '{"target": {"name": "Save", "role": "btn"}}'
```

Pass `--image-out /tmp/shot.jpg` to `call` to save returned screenshots to a file.

## Chromium / Electron / Qt Accessibility

`linux-desktop-mcp` sets `org.a11y.Status.IsEnabled = true` on the session bus on connect (`linux-desktop-mcp doctor` shows the current value). Apps that were already running or need explicit opt-in:

- **Chromium / Electron:** launch with `--force-renderer-accessibility` (or `ACCESSIBILITY_ENABLED=1`)
- **Qt:** launch with `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`

## Tested Apps (Hyprland)

- **GTK3 / GTK4** (`nautilus`, `gnome-text-editor`, GTK file dialogs): full AT-SPI2 tree
- **Firefox:** AT-SPI2 tree (web forms, values, static text)
- **Qt** (VLC, Qt5 under XWayland): AT-SPI2 tree with `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`
- **Chromium / Chrome:** AT-SPI2 tree with `--force-renderer-accessibility`
- **ONLYOFFICE Desktop Editors:** vision fallback for canvas; AT-SPI2 tree for native GTK dialogs
- **Logisim-evolution:** vision fallback
