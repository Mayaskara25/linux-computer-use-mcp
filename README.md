# linux-desktop-mcp

[![crates.io](https://img.shields.io/crates/v/linux-desktop-mcp.svg)](https://crates.io/crates/linux-desktop-mcp) [![CI](https://github.com/Mayaskara25/linux-computer-use-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/Mayaskara25/linux-computer-use-mcp/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE) [![linux-desktop-mcp MCP server](https://glama.ai/mcp/servers/Mayaskara25/linux-computer-use-mcp/badges/score.svg)](https://glama.ai/mcp/servers/Mayaskara25/linux-computer-use-mcp)

**Native Linux & Wayland desktop control for AI agents** — a Rust MCP server using live **AT-SPI2** accessibility trees and **`/dev/uinput`** virtual input.

https://github.com/user-attachments/assets/9b01da72-b3f6-431b-b3b1-7199ed2c98c8

*You type on the left; on the right, Claude fills in a sign-up form in Firefox on a screen of its own (`serve --virtual-screen`). Your keyboard and mouse stay yours.*

## Highlights

- **Semantic UI first, vision fallback when needed:** reads AT-SPI2 accessibility trees so agents target `"Save"` by name/role instead of guessing pixels, with screenshot + zoom + optional `tesseract` OCR for canvas apps.
- **A screen of its own (`serve --virtual-screen`):** the agent opens and uses apps on a hidden screen while you keep working; watch it with `linux-desktop-mcp screen view`.
- **Apps without an accessibility tree:** text and icons are read from the picture and become clickable elements like any other.
- **Native input, no root daemon:** real keyboard/mouse events via `/dev/uinput` (`0.00 px` pointer error verified on Hyprland) using a seat-local `uaccess` rule.
- **Built-in safety & visibility UX:** live `wlr-layer-shell` screen border (observing / controlling / asking / stopped), interactive **handover** mode, Waybar status module, workspace confinement, lock-screen guard, and a global **panic-stop** hotkey.
- **Fast, tiny Rust binary:** ~3.4 MB stripped binary, zero Python/GI dependencies, `< 1 ms` warm AT-SPI2 snapshots, and optional warm UNIX-socket daemon mode.

## Desktop Support

- **Tested & ready:** Hyprland (Wayland) — tested with Claude Code and Antigravity (Gemini) on GTK3/4, Firefox, Qt, Chromium, ONLYOFFICE, and Logisim.
- **Verified on one native session (Plasma 6.8, one 1080p screen, 100–150% scaling):** KDE Plasma 6 (Wayland, KWin scripting + ScreenShot2 + KGlobalAccel).
- **Ferron (Wayland)** uses `NIRI_SOCKET` for window listing, focus and workspace moves, and `grim` for screenshots. Keep `XDG_CURRENT_DESKTOP=ferron`, `WAYLAND_DISPLAY` and `NIRI_SOCKET` in the server environment. Workspace labels use stable `id:<number>` values across monitors. Absolute window resizing and positioning are unavailable.
- **Implemented, needs native testing:** Sway / wlroots, and X11 / Xvfb.
- **Verified on one native session (GNOME 51, one 1080p screen):** GNOME (Wayland), with a small Shell extension that `linux-desktop-mcp setup` installs ([details](docs/SETUP.md#gnome-wayland)). The extension also draws the border and the Allow/Deny card, and puts the status and a Stop button in the top bar; there is no canvas (`overlay_*`).
- **Coming soon:** AUR package, once AUR sign-ups reopen.

## Claude Code, Codex and Antigravity

[Install the plugin](docs/PLUGINS.md) in each client and share one Linux executable. Use separate stdio processes by default or opt into one local daemon. The plugin includes the desktop skill. Terminal and browser debugging access are opt-in.

## Quick Start

Download the ready-made binary (x86_64, no compiler needed):

```bash
mkdir -p ~/.local/bin
curl -fLO https://github.com/Mayaskara25/linux-computer-use-mcp/releases/latest/download/linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz &&
  tar -xzf linux-desktop-mcp-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/bin
```

Make sure `~/.local/bin` is in your `PATH`.

Or build it from crates.io:

```bash
cargo install --locked linux-desktop-mcp
```

There is also an [Arch PKGBUILD](docs/SETUP.md).

Give your desktop session `/dev/uinput` access (one-time) and verify:

```bash
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/70-linux-desktop-mcp.rules
sudo modprobe uinput && sudo udevadm control --reload && sudo udevadm trigger --name-match=uinput
linux-desktop-mcp doctor
```

Add to your MCP client (Claude Code, Antigravity, Codex):

```json
{
  "mcpServers": {
    "linux-desktop": {
      "command": "linux-desktop-mcp",
      "args": ["serve"]
    }
  }
}
```

Then give your agent the bundled skill, so it knows the fast way to use the tools instead of finding out by trial and error:

```bash
linux-desktop-mcp skill --install
```

## Documentation

- **[Virtual screen](docs/SETUP.md#virtual-screen)** — give the agent a screen of its own, so it never touches yours.
- **[Setup, Daemon Mode & Toolkit Tips](docs/SETUP.md)** — prebuilt binaries, Arch `PKGBUILD`, `--read-only` / `--allow-workspace` flags, warm UNIX-socket daemon, and Chromium/Qt accessibility flags.
- **[Safety, Overlay, Waybar & Handover](docs/SAFETY.md)** — screen-in-use border states, Waybar config, handover mode, and panic-stop keybindings.
- **[MCP Tools Reference](docs/TOOLS.md)** — all tools, name targets, `desktop_batch` patterns, and vision fallback.
- **[Benchmarks](BENCHMARKS.md)** · **[Testing & App Matrix](docs/TESTING.md)** · **[Contributing](CONTRIBUTING.md)** · **[Changelog](CHANGELOG.md)** · **[Security](SECURITY.md)**

---

*Repo: `linux-computer-use-mcp` · Crate & binary: `linux-desktop-mcp` · License: [MIT](LICENSE) · `mcp-name: io.github.Mayaskara25/linux-desktop-mcp`*
