# Roadmap

## Direction

**Be the most reliable and cheapest way for an AI agent to operate a Linux desktop, using whichever channel
works best for each app.**

Accessibility trees can't be fixed for every app: what an app exposes is up to its toolkit and its
developers, and some apps (canvas apps, games, terminals, many Java apps) expose nothing. So the server is a
hybrid, and it chooses the channel per app:

1. **Accessibility tree (AT-SPI2) first.** Structured, cheap (~100–350 tokens per view vs ~1,200 for a
   screenshot) and robust (models target names, not pixels). Full support for a defined set of toolkits.
2. **Vision fallback, done well.** Screenshots with Set-of-Mark labels, an OCR text layer and a zoom tool for
   apps with no useful tree. Automatic, so the model doesn't have to discover the tree is empty.
3. **Fewer model turns everywhere.** Wall time is dominated by model turns (2–17 s each), not tool latency
   (~0.3 s). Name targets, `wait_for` and `expect` let one call cover a whole flow.

What makes this project worth using, and where effort should go:

- **Wayland that works:** input via `/dev/uinput`, which works on every compositor.
- **First-class GNOME and KDE support**, not just tiling compositors.
- **Safety:** the screen-in-use border, the panic stop (`linux-desktop-mcp stop`) and the workspace guard.
- **Token efficiency**, measured and published.
- **Proof:** a repeatable live test suite with objective checkers, run for every release.

## Support model

Two independent layers must work for a desktop to be "supported":

### Layer A: desktop/compositor integration (windows, focus, screenshots, border)

| Capability | Hyprland | Sway / wlroots | KDE Plasma (Wayland) | GNOME (Wayland) | X11 |
|---|---|---|---|---|---|
| Input (uinput) | ✅ | ✅ | ✅ | ✅ | ✅ |
| List windows + geometry | ✅ | ✅ | ⏳ KWin scripting over D-Bus | ⏳ bundled GNOME Shell extension | ✅ |
| Focus window | ✅ | ✅ | ⏳ KWin scripting | ⏳ extension | ✅ |
| Screenshots | ✅ grim | ✅ grim | ⚠️ portal → ⏳ KWin ScreenShot2 | ⚠️ portal → ⏳ extension | ✅ |
| Screen-in-use border | ✅ layer-shell | ✅ layer-shell | ✅ layer-shell (verify) | ⏳ extension | ⏳ |
| Workspace guard | ✅ | ⏳ | ⏳ virtual desktops | ⏳ workspaces | ⏳ |

✅ done · ⚠️ works with limits · ⏳ planned

Why window geometry matters: on Wayland, AT-SPI reports element positions relative to their window. Without
the window's position on screen, element clicks can't be mapped to screen coordinates. Window listing is
therefore a prerequisite for reliable element clicks, not a nice-to-have.

- **KDE:** KWin accepts scripts via `org.kde.KWin /Scripting` (the `kdotool` approach). This gives window list,
  geometry and activation with no extra install. KWin supports wlr-layer-shell, so the existing overlay should
  work. Screenshots: `org.kde.KWin.ScreenShot2` (needs the desktop-file authorization) or the portal.
- **GNOME:** Mutter deliberately blocks window enumeration for outside clients, and has no layer-shell. Ship
  a small GNOME Shell extension (`linux-desktop-mcp@…`) exposing a D-Bus API: list windows with geometry, focus,
  screenshot (no portal prompt), and the border overlay. Package it with the AUR package and document manual
  install.

### Layer B: app toolkits (accessibility tree quality)

| Tier | Toolkits / apps | Commitment |
|---|---|---|
| **Tier 1: full tree support** | GTK3, GTK4/libadwaita (GNOME apps), Qt5/Qt6 (KDE apps), Firefox (Gecko), Chromium/Electron | Quirks fixed here; regression tests with recorded trees; listed in the README with test results |
| **Tier 2: vision** | Java/Swing without the ATK bridge (Logisim), ONLYOFFICE, games, terminals, canvas apps | Screenshot + OCR + zoom path kept excellent; no per-app tree hacks |

Notes:
- Qt needs the accessibility bus enabled (`QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1` or the a11y status flag the
  server already sets). Verify on Plasma.
- Chromium/Electron need `--force-renderer-accessibility` for web content. Document it, and detect it in `doctor`.
- Quirks in Tier 1 toolkits are reported upstream (GTK, Mozilla, Qt) when they are bugs there, and worked
  around here with a test.

## Releases

### 0.2.0: reliability (in progress)
- Done: human-like pointer (glide + hover, notch scrolling), Gecko/GTK4 tree fixes, field values, static
  text, the workspace guard, `step_delay_ms`, `call --image-out`.
- In progress: B7 (off-viewport rows), B8/B9 (GTK3 popup and Save-dialog clicks), name targets in actions and
  batches, `desktop_wait_for`, `expect` checks in batches.
- Before tagging: test one Qt app and one Electron app; add the support tables above to the README; a third live
  round (Antigravity) to confirm the turn savings.

### 0.3.0: GNOME and KDE as first-class desktops
- KDE backend via KWin scripting: windows, geometry, focus, virtual-desktop guard; verify the overlay.
- GNOME Shell extension: windows, geometry, focus, screenshot, border; the workspace guard.
- `doctor` checks per desktop (extension installed? Qt a11y on? portal permission?).
- Live test rounds on a Plasma session and a GNOME session, using the same suite.

#### Test setup for GNOME/KDE (native sessions, separate user)
Native sessions are preferred over VMs: ~1 GB total vs ~25–40 GB for two guest disks, and uinput/AT-SPI/GPU
behave exactly as for real users. Use a **dedicated test user**, so the desktops' config changes (Plasma rewrites
the GTK settings in `~/.config/gtk-3.0` and `gtk-4.0`, and both add portal and autostart entries) can't leak into
the main user's session, and test agents can't touch real files.

```bash
sudo pacman -S --needed plasma-desktop kwin plasma-workspace konsole dolphin kate      # ~130 MB download
sudo pacman -S --needed gnome-shell gnome-session mutter gnome-control-center           # ~100 MB download
sudo useradd -m mcptest && sudo passwd mcptest   # /dev/uinput comes from the uaccess udev rule while logged in at the seat
```

Log out, choose `mcptest`, then pick **Plasma (Wayland)** or **GNOME** at the login screen (sddm/greetd).
Install the server for that user (`cargo install` or the package), add the agent's MCP config in that home
directory, and copy the `mcp-test` fixtures and checkers there. Only one desktop can be tested at a time
(log out to switch).

### 0.4.0: vision fallback and scale
- Automatic fallback: an empty or useless tree returns a marked screenshot with a hint.
- OCR text layer (tesseract, optional dependency): on-screen words with boxes as cheap text for Tier 2 apps.
- Zoom tool: a full-resolution crop of a region (agents currently crop screenshots themselves).
- Toolkit profiles: move per-toolkit quirks out of the walker into one table; record real trees as test
  fixtures so a fix for one toolkit can't break another.
- Walker performance only where a real app needs it: stop at the token budget, bulk fetch via
  `org.a11y.atspi.Cache.GetItems`, incremental updates from AT-SPI change events.

### Later
- Sway/wlroots workspace guard, X11 overlay.
- Non-US keyboard layouts for direct typing.
- Signed releases; distro packages beyond the AUR.

## Non-goals
- Per-app tree hacks for apps outside Tier 1.
- Replacing direct APIs. If an agent has a shell, editing a `.docx` with a script beats clicking through an
  office suite. This tool is for what has no API, or for when the GUI itself is the thing being tested.
- Unattended control of the user's main session without visible indication. The border and panic stop stay
  mandatory features.

## How progress is measured
Each release reruns the live suite (`docs/TESTING.md`, round handoffs in `~/mcp-test` style) with objective
checkers. It records success, tool calls, model turns, screenshots, tokens and wall time per task, and compares
them with the previous release.
