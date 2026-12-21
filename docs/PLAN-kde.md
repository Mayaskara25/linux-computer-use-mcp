# KDE Plasma backend: implementation plan (handoff)

Status: built on branch `kde`, checked in a native Plasma 6.8.4 session on 2026-12-22 (one 1920x1080 screen,
scale 1). Results and what is still open: "Native round" at the end. The rest is the original handoff.
The maintainer reviews the branch at the end. This plan describes what to build and the constraints.
Investigate how; where this plan guesses an API and the real one differs, follow the real one and say so.

## Why

On Plasma (Wayland) the server falls back to `PortalBackend("kde-portal")` (`src/backends/portal.rs`). That
backend lists no windows and can't focus one, so on Plasma:
- element clicks can't be mapped to screen coordinates (AT-SPI positions are window-relative on Wayland);
- there's no workspace guard, and no screen leases or handovers (both switch to a window's workspace);
- every screenshot goes through a portal prompt.

Background input (`pointer:false`) and the overlay already work, because they don't depend on the
compositor. The work is a real `KdeBackend` implementing `CompositorBackend` (`src/backends/mod.rs`).

## What KWin offers (verify each against KWin 6)

- **Window list, geometry, focus, desktops, cursor: KWin scripting over D-Bus.**
  - Load a JS script with `org.kde.KWin /Scripting org.kde.kwin.Scripting.loadScript(path, name)`, then run
    it via `/Scripting/Script<N>` (`run`, later `stop`). Unload it afterwards; leftover scripts pile up.
  - The script returns results by calling back into a D-Bus name our daemon owns (`callDBus(...)`). This is
    how `kdotool` works, and it is the reference implementation to read. Scripts can't return values
    directly, and parsing `print()` output from the journal is fragile.
  - KWin 6 script API: `workspace.windowList()`, `window.internalId` (UUID: use it as `WindowInfo.id`),
    `window.pid`, `window.resourceClass`, `window.caption`, `window.frameGeometry`, `window.desktops`,
    `workspace.currentDesktop`, `workspace.desktops`, `workspace.activeWindow` (assign to focus),
    `workspace.cursorPos`. Plasma 5 used different names (`clientList()` and others). Plasma 6 is required;
    Plasma 5 is optional (say what you did).
  - Skip non-normal windows (docks, panels, desktop, notifications, our own overlay), the way the Hyprland
    backend skips unmapped clients.
- **Workspaces = virtual desktops.**
  - `WindowInfo.workspace` is the desktop's stable name or its 1-based number. Pick one and document it
    (`--allow-workspace 2` must be easy to write).
  - Windows on all desktops need a rule; refusing them is the safe default.
  - `visible_workspaces()` returns the current desktop. With several screens, check whether KWin shows one
    desktop per screen or one for all.
  - `move_window_to_workspace()` sets `window.desktops`, without switching the user's view (it is used to
    rehome dialogs).
- **Focus that switches desktop.**
  - Leases and handovers rely on `focus_window()` showing the window, as Hyprland does when focusing a
    window on another workspace.
  - Check that activating a window on another desktop switches to it, and that focus stealing prevention
    doesn't refuse an activation that comes from a script. If KWin refuses, find the supported way and
    document it.
- **Window events** (optional, wanted): a long-running script connects `workspace.windowAdded`,
  `windowRemoved` and `windowActivated` to `callDBus`. This feeds `subscribe_window_events`
  (`window.opened`/`closed`/`focused`).
- **Screenshots.**
  - `org.kde.KWin.ScreenShot2` gives silent captures (full screen, a region or one window) to an authorized
    client. Authorization is an `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2` line in an
    installed `.desktop` file matching our executable. Find out exactly what KWin 6 checks.
  - If it is authorized, use it. If not, fall back to the portal with a clear `doctor` line explaining how
    to authorize (the AUR package can install the `.desktop` file).
  - Pixel captures of windows on a hidden desktop must stay refused (same rule as Hyprland).
- **Compositor shortcuts for handover confinement.**
  - Plasma binds non-Super shortcuts out of the box (for example Ctrl+Alt+T opens Konsole). The static
    denylist in `src/input/uinput.rs` doesn't cover them.
  - Implement `key_bindings()` from KGlobalAccel over D-Bus (`org.kde.kglobalaccel`: components and their
    active shortcuts). Map them to `CompositorBinding`.
  - Return `Err` (fail closed) when reading fails, and `Ok(None)` only if there is truly no way to read them.
- **Overlay (layer-shell).** KWin supports `wlr-layer-shell`, so verify the border, badge, prompt cards,
  canvas and picker, input regions (only buttons take clicks), keyboard interactivity (the overlay must never
  take keyboard focus), and stacking above fullscreen windows. Hover fade reads the cursor from Hyprland
  (`hypr_cursor_pos` in `src/overlay/mod.rs`); give it a backend-neutral source, or leave it off on KDE.
- **Input:** `/dev/uinput` works the same on KWin. Check that KWin's pointer acceleration doesn't distort the
  absolute moves (Hyprland needed no change).

## Where it goes

| Area | Files |
|---|---|
| New backend | `src/backends/kde.rs` (+ the KWin JS scripts, embedded with `include_str!`) |
| Selection | `src/backends/mod.rs` (`detect_backend`: `CompositorKind::Kde` → `KdeBackend`, portal as fallback if KWin scripting is unreachable) |
| Doctor/setup | `src/doctor.rs`, `src/setup.rs` (KWin reachable? ScreenShot2 authorized? Qt a11y on?) |
| Overlay | `src/overlay/mod.rs` (cursor source for hover fade, if done) |
| Docs | `ROADMAP.md` table (KDE column), `README.md` support list, `docs/SETUP.md` (KDE section), `CHANGELOG.md` (Unreleased) |
| Packaging | `packaging/aur/` (the `.desktop` file for ScreenShot2 authorization, if used) |

Keep everything compositor-specific inside the backend. The MCP layer, leases, handover and the gate must
not learn about KDE. If one of them needs something new from the backend, add a trait method with a
default, as `key_bindings()` was added.

## Work items, in order

1. `KdeBackend` skeleton, D-Bus plumbing (zbus, already a dependency), and the script runner: load, run,
   collect the callback, unload, with a timeout. Concurrency matters: two calls at once must not mix up
   their replies.
2. `list_windows`, `focus_window`, `desktop_bounds`, `visible_workspaces`, `cursor_pos`,
   `move_window_to_workspace`.
3. Screenshots: ScreenShot2 when authorized, portal otherwise; refuse hidden-desktop window captures.
4. `key_bindings()` from KGlobalAccel.
5. Window events (optional).
6. Doctor and setup lines; docs; the AUR `.desktop` file if needed.

## Testing

- **Unit tests, no KDE needed:** parsing of the script callbacks and KGlobalAccel replies from recorded
  JSON/D-Bus data, desktop naming, workspace-guard decisions, the fallback to the portal, and fail-closed
  bindings. Use the fake backends the other tests use.
- **Nested KWin under Hyprland, no logout needed** (needs `sudo pacman -S kwin`, about 11 MB, plus
  `konsole`/`dolphin` for test windows):
  - Run `dbus-run-session -- kwin_wayland --socket wayland-kde --width 1600 --height 900 --xwayland` in a
    window on workspace 9.
  - It needs its own D-Bus session so its `org.kde.KWin` doesn't collide with anything. Start the test
    daemon and test apps inside that session with `WAYLAND_DISPLAY=wayland-kde`, so AT-SPI and KWin are the
    nested ones.
  - `kwin_wayland --virtual` (headless) also works for D-Bus-only checks.
  - Check window listing, focus, desktops, events, bindings, ScreenShot2, the overlay rendering inside the
    nested KWin, and `pointer:false` actions on the toolkit apps in `tests/apps/` (form task, Qt5 included).
  - **No real pointer or keyboard input in the nested session.** `/dev/uinput` events go to the host
    Hyprland's focused window, not to the nested KWin. Real-input checks belong to the native round below.
- **Native Plasma session (the maintainer runs it, the agent prepares it):** ROADMAP "Test setup for
  GNOME/KDE" has the install commands and the dedicated `mcptest` user. The agent writes:
  - the exact install commands (the maintainer runs `sudo`);
  - a self-checking script, for example `~/mcp-test/kde/run-checks.sh`, that the maintainer runs in a
    terminal inside the Plasma session as `mcptest`. It starts a test daemon and the test apps, drives the
    checks over the socket, and prints a pass/fail report to paste back. Cover real-input clicks on the
    toolkit apps, the workspace guard, a screen lease with the Allow card, a handover with Take back,
    refused Ctrl+Alt+T/Meta shortcuts during a handover, ScreenShot2, and the overlay;
  - a short list of what the maintainer must click (cards and badge buttons), and what they should see.

## Ground rules (this machine)

- 5.7 GB RAM: `CARGO_BUILD_JOBS=2 nice -n 15`, one cargo command at a time. Finish with `cargo fmt`,
  `cargo clippy --all-targets -- -D warnings` and `cargo test`, all green.
- The maintainer's Hyprland desktop is live. Test windows go on workspace 9 only:
  `hyprctl dispatch 'hl.dsp.exec_cmd("cmd", { workspace = "9 silent" })'` (Hyprland 0.57 syntax; the old
  `dispatch exec "[workspace 9 silent] …"` fails), then refocus the previous window with
  `hyprctl dispatch 'hl.dsp.focus({ window = "address:0x…" })'`.
- Stop only processes you started, by PID. No `pkill -f`/`pgrep -f` with loose patterns. Never touch the
  maintainer's overlay (`~/.cargo/bin/linux-desktop-mcp overlay`) or their `serve` daemons. Test daemons use
  their own `--socket` and `LINUX_DESKTOP_MCP_STATE_DIR`.
- `sudo` (package installs, `useradd`) is the maintainer's: write the commands and ask.
- No `cargo install`. Commit on `kde` only. No merge, push, tag or publish.
- If something needs a decision that changes behaviour outside KDE, stop and report it instead of choosing.


## Native round (2026-12-22): results and gaps

The nested-KWin tests could not send real input, so they passed with a bug that broke every real click on an
accessibility element. Real-input checks in a native session are part of "done", not a later round.

**Gaps in the plan, now fixed**
- **Frame or content geometry?** The plan only said `frameGeometry`. AT-SPI positions are relative to the
  content, so clicks landed one titlebar (40 px) too high. The backend reports `clientGeometry`.
- **What the user sees between actions.** The border vanished 2 s after each call, so a thinking agent looked
  finished and a finished one looked no different. `desktop_status` and the thinking/finished states fix this
  on every desktop.
- **A badge that stays can hide the app from the agent.** KWin scripts can set `excludeFromCapture` (6.6+), so
  our surfaces are left out of screenshots. Hyprland and Sway full-screen shots still contain them.
- **Installing without the AUR package.** `setup` writes the ScreenShot2 desktop entry and says how to bind
  the stop and take-back commands, which Plasma has no default for.
- **Dialogs opened by the agent** were taken for the user stepping in (any desktop; found with Kate).

**Fractional scaling: works.** At 125% and 150% (changed live, daemon running), real clicks were exact in screen
and screenshot space, and ticked the right box in GTK3, GTK4 and Qt5.

**Testing trap:** don't run a nested KWin through `dbus-run-session` with the real `XDG_RUNTIME_DIR`. The bus
services it starts replace the real session's `at-spi/bus_0` socket, and apps started later get no accessibility
(repair: `systemctl --user restart at-spi-dbus-bus.service`). They can also open portal dialogs on the real screen.
Set a private `XDG_RUNTIME_DIR` before `dbus-run-session`.

**Not tested yet**
- More than one screen (geometry, badge placement, ScreenShot2 pixel mapping).
- KWin older than 6.8: the ScreenShot2 authorization path and the desktop entry `setup` writes.
- Tiling, activities, per-screen virtual desktops, screen-edge actions, Plasma on X11.
- Non-US keyboard layouts (typing goes through US keycodes on every desktop).

**Behaviour to know about**
- Plasma locks after 5 idle minutes by default. Input is refused while locked, so an unattended task stops there.
- A window snapshot shows the content only. Titlebar buttons need a full-screen snapshot (`window_id: "all"`)
  or a shortcut.
