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
- **A stable local API** (`docs/PROTOCOL.md`, `desktopProtocol: 1`) that other local programs, first of all
  [`saathi`](../saathi), can build on, while this binary stays zero-network.

## Support model

Two independent layers must work for a desktop to be "supported":

### Layer A: desktop/compositor integration (windows, focus, screenshots, border)

| Capability | Hyprland | Sway / wlroots | KDE Plasma (Wayland) | GNOME (Wayland) | X11 |
|---|---|---|---|---|---|
| Input (uinput) | ✅ | ✅ | ✅ | ✅ | ✅ |
| List windows + geometry | ✅ | ✅ | ✅ KWin 6 scripting over D-Bus | ✅ bundled GNOME Shell extension | ✅ |
| Focus window | ✅ | ✅ | ✅ KWin 6 scripting (switches desktop) | ✅ extension (switches workspace) | ✅ |
| Screenshots | ✅ grim | ✅ grim | ✅ KWin ScreenShot2 (portal fallback) | ✅ portal (asks once) | ✅ |
| Screen-in-use border | ✅ layer-shell | ✅ layer-shell | ✅ layer-shell | ✅ extension | ⏳ |
| Workspace guard | ✅ | ⏳ | ✅ virtual desktops (`"1"`, `"2"`, …; `"all"` refused) | ✅ workspaces (same rules) | ⏳ |
| Cursor query (`desktop_cursor`) | ✅ hyprctl | ⚠️ `supported:false` (no cursor query in sway IPC) | ✅ KWin 6 scripting | ✅ extension | ✅ xdotool |
| Background input (`pointer:false`) | ✅ AT-SPI | ✅ AT-SPI (not live-tested) | ✅ AT-SPI | ✅ AT-SPI | ✅ AT-SPI |
| Companion canvas (`overlay_*`) | ✅ layer-shell | ✅ layer-shell | ✅ layer-shell | ⏳ extension | ⏳ |
| Allow/Deny card | ✅ layer-shell | ✅ layer-shell | ✅ layer-shell | ✅ extension | ⚠️ notification |
| Virtual screen (`--virtual-screen`) | ✅ | ⏳ untested | ⏳ untested (headless sway, any host) | ⏳ untested (headless sway, any host) | ⏳ untested |

✅ done · ⚠️ works with limits · ⏳ planned

Why window geometry matters: on Wayland, AT-SPI reports element positions relative to their window. Without
the window's position on screen, element clicks can't be mapped to screen coordinates. Window listing is
therefore a prerequisite for reliable *pointer* clicks, not a nice-to-have. Background input (`pointer:false`)
and the virtual screen don't depend on it, which is what makes them useful on GNOME/KDE before 0.6.

- **KDE:** KWin accepts scripts via `org.kde.KWin /Scripting` (the `kdotool` approach). This gives window list,
  geometry and activation with no extra install. KWin supports wlr-layer-shell, so the existing overlay should
  work. Screenshots: `org.kde.KWin.ScreenShot2` (needs the desktop-file authorization) or the portal.
- **GNOME:** Mutter deliberately blocks window enumeration for outside clients, and has no layer-shell. Ship
  a small GNOME Shell extension (`linux-desktop-mcp@…`) exposing a D-Bus API: list windows with geometry, focus,
  screenshot (no portal prompt), cursor position, the border, and the companion canvas (same `overlay.sock`
  requests as the layer-shell renderer). Package it with the AUR package and document manual install.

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

## Safety invariants for the new modes

0.3–0.5 add ways to act that don't move the visible pointer, or that act off-screen. These rules hold for all of
them and are enforced in this binary, never left to clients such as `saathi`:

1. **Background input is input.** `pointer:false` actions (AT-SPI `DoAction`, `GrabFocus`, `EditableText`,
   `Selection`) are mutating tools: they take the `input_lock` (shared, one at a time per app; real
   input takes it alone), and are refused by the panic stop, the
   session-lock guard and `--read-only`, exactly like uinput input.
2. **The workspace guard checks the target, not just the focus.** For `pointer:false` actions the window that
   owns the target element must be on an allowed workspace; the focused window is irrelevant. Otherwise
   background mode would bypass `--allow-workspace`.
3. **Always a visible indication.** The border shows *controlling* (orange) for background input on the host
   session, even though the pointer doesn't move. While a virtual screen session is acting, the host shows a
   status indicator (border or canvas badge naming the virtual screen); the PiP preview is optional, the
   indicator is not.
4. **One panic stop for everything.** `linux-desktop-mcp stop` (and the canvas `[Stop]` button, which calls the
   same code path) halts host input, background input and virtual-screen input.
5. **Host lock means stop.** While the host session is locked, the virtual screen also refuses input and canvas
   items are hidden, so nothing runs or renders unattended behind the lock screen.
6. **Zero network still holds.** `screen view` is a local window fed by local captures; nothing listens.
7. **Launching programs is opt-in.** `desktop_launch` works only on a virtual screen. It takes an argv array, never
   a shell string.

## Releases

### 0.2.x: reliability (released)
- **0.2.0** (2026-12-09): human-like pointer (glide + hover, notch scrolling), Gecko/GTK4 tree fixes, field
  values, static text, the workspace guard, `step_delay_ms`, `call --image-out`, B7 (off-viewport rows),
  B8/B9 (GTK3 popup and Save-dialog clicks), name targets in actions and batches, `desktop_wait_for`, `expect`
  checks in batches, the border, `status`, `stop`/`resume`.
- **0.2.1** (2026-12-09): `desktop_zoom`, `desktop_ocr`, session-lock guard, password fields never read,
  pixel captures of hidden-workspace windows refused.
- **0.3.0** (2026-12-19): protocol v1 (handshake, capabilities, up to 32 sessions with their own element IDs),
  background input (`pointer:false`) settled on the app's events, `desktop_cursor`, `setup`, Firefox pages on
  hidden workspaces, Qt popup menus, popups rehomed from the user's workspace; live round 4 + a second machine.
- **0.3.1** (2026-12-19): auto input mode by default (background first, then focus + real input on a visible
  workspace), Firefox crash on `GetActions` avoided, guessed element IDs and keys after a focus change refused.
- **0.3.2** (2026-12-20): `desktop_review` (a text journal of the session's input actions and their effects),
  background dropdowns (`<select>`, GTK4), off-screen page and list rows reached by name with `target.near`,
  GTK3/GTK4/Qt5 benchmark apps (hidden-workspace layout gaps handled), all 130 AT-SPI roles, `--vision-only`.
- **0.4.0** (2026-12-22): screen requests and leases (`desktop_request_screen`, an Allow/Deny card on the
  overlay), handover mode (`mode: "handover"`, `linux-desktop-mcp handover` / `takeback`, confined to one
  window, live compositor shortcuts refused), `--confirm-before` for Publish/Save/Post clicks, the companion
  canvas (`overlay_bubble`/`text`/`image`/`draw`/`clear` over `overlay.sock`), events (`desktop/subscribe`),
  `settle: "auto"`, learned app profiles, the background work badge, and hidden-Firefox fixes (YouTube upload).
- **0.4.1** (2026-12-22): KDE Plasma 6 backend (KWin scripting, ScreenShot2, KGlobalAccel), on-screen task status
  on every desktop (`desktop_status`), screenshots that wait out closing dialogs, typing into dialogs the agent
  just opened.
- **0.4.2** (2026-12-22): the agent skill (`linux-desktop-mcp skill --install`) and GTK3 dropdowns that are really set
  in the background.
- **Carried over, now done:** Qt (VLC) and Chromium (Chrome) tested in live round 3 and listed in the README
  "Tested with"; round 3 confirmed the turn savings where nothing went wrong (a form in one batch call).

### 0.3.0: protocol v1 and background primitives (unblocks `saathi`)
Stack plan Milestone 1. Everything `saathi` needs to start; also useful to any MCP agent on its own.
See [`docs/SAATHI_STACK_PLAN.md`](docs/SAATHI_STACK_PLAN.md) §2–3 and [`docs/PROTOCOL.md`](docs/PROTOCOL.md).
- **Concurrent socket sessions (`desktopProtocol: 1`):** split `McpServer` into `SharedDaemon` +
  per-connection `ClientSession` (`eNN` IDs, diff baseline, `ShotTransform`); read-only tools run in parallel,
  mutating tools serialize on one `input_lock` (pointer, keys and clipboard restore never interleave).
- **Connection rules:** no idle disconnect between requests (warm connections), a timeout only once part of a
  line has arrived, the 16 MiB line cap, at most 32 sessions, `ping`.
- **Handshake:** `desktopProtocol: 1` and the `capabilities.desktop` block; error prefixes in PROTOCOL §3
  frozen for protocol v1.
- **Client identity:** `client` field in the state file; `status` / `--waybar` show who is observing or
  controlling.
- **Smart `desktop_press`:** AT-SPI action chosen by name (`action` argument, else click/press/activate/…)
  instead of `DoAction(0)`.
- **`pointer:false` on `desktop_press` / `desktop_focus` / `desktop_type`:** `Action`, `Selection.SelectChild`,
  `GrabFocus`, `EditableText`; `desktop_type` gains `element_id` / `target` and `replace`. Refuses with
  `pointer:false refused:` when the element lacks the interface, without touching uinput.
- **`desktop_cursor`:** `cursor_pos` on the `CompositorBackend` trait (Hyprland, X11 via xdotool;
  `supported:false` elsewhere) and the agent's last pointer position, so clients detect a human takeover.
- **Safety invariants 1–3 above** (background input guarded, workspace guard on the target window, border
  shows background control).
- **`setup` and `doctor`:** `linux-desktop-mcp setup` writes and enables the systemd user unit (`serve
  --socket`) and checks the uinput udev rule; `doctor` reports the socket, the protocol version and whether
  `saathi` is installed.
- **Executable spec:** `tests/protocol_doc.rs` runs the tagged examples in `docs/PROTOCOL.md`.
- **Backend-neutral seams (so GNOME/KDE can land later without API changes):** no tool or protocol field names
  a compositor; capabilities are reported, not assumed; the canvas protocol (0.4) is defined on
  `overlay.sock`, independent of the layer-shell renderer.

### 0.4.0: companion canvas
Stack plan Milestone 3 (`saathi` Milestone 3 pairs with it).
- **Background and screen handoff (from the 0.3.2 toolkit rounds):** the overlay shows where input goes, by
  shape as well as colour: a corner badge for background work on another workspace (the user keeps working),
  thin blue border while reading the visible screen, pulsing amber while asking for the screen, solid orange
  with a countdown while using it, red when stopped. Background work no longer shows the orange border.
  When real input is needed (no tree, GTK4 check buttons, Qt5 combo boxes), the server asks the user (desktop
  notification Allow/Deny or a hotkey; never approvable from the chat) for a short lease naming the steps;
  on Allow it saves the user's window and cursor, switches to the agent's workspace, acts, verifies, and
  always switches back; user mouse/keyboard activity aborts the lease. Requests return `pending` (the model
  keeps working) and wait indefinitely by default; only time-bound tasks (a queue slot, a ticket) pass a
  `deadline`, shown as a draining progress bar in the notification, and expiry is reported as "not approved
  in time". Long-pending requests also show on the badge. Leases go into the `desktop_review` journal.
- `overlay.sock` (`0600`, `SO_PEERCRED`) for 20–60 Hz updates; `inotify` on the state file stays for the border.
- Renderer: `smithay-client-toolkit` layer-shell + `cosmic-text` + `tiny-skia`, HiDPI, click-through by default.
- Tools: `overlay_bubble` (streaming text, status, `choices`, `show_stop`), `overlay_text`, `overlay_image`
  (PNG/JPEG, regular files only, size cap), `overlay_draw` (point, box, circle, arrow), `overlay_clear`.
- **Clickable controls and the way back to the client:** input region only over buttons; choice clicks
  reach the owning session as `desktop/event` notifications, or synchronously with `wait: true` for
  plain MCP clients (PROTOCOL §5). `[Stop]` engages the panic stop directly.
- Rules: items belong to the session that drew them and are cleared when it disconnects; unpinned items need
  a TTL; allowed under `--read-only` (no input reaches apps); hidden while locked; `{ "supported": false }`
  where there is no layer-shell.
- Events framework (`desktop/subscribe`, `capabilities.desktop.events: true`) ships here, with the `overlay`
  topic and the `window` topic (Hyprland `.socket2.sock`, Sway IPC events; KWin/extension signals in 0.6), so
  clients react to dialogs instead of polling.
- **Event-driven settling (`settle: "auto"`):** (0.3.0 already settles `pointer:false` actions on the target
  app's events; this extends it to every action's observation) after an action, return as soon as AT-SPI change events and
  window events have been quiet for ~50 ms (capped by `settle_ms`), instead of always sleeping 150 ms. The
  result reports `settled_ms`. Cuts the fixed wait from every step of every agent, not only `saathi`.
- **Learned app profiles:** a small local file (`~/.local/state/linux-desktop-mcp/`, keyed by window class,
  plus the site's domain for browsers, entries expiring after a few weeks) remembers what the daemon measured:
  apps that send no AT-SPI events (skip the 1.5 s event wait for a short fixed one), pixels per scroll notch,
  elements whose action only works on a child or parent, how long a page takes to build after launch, popups
  that open on the wrong workspace. Measurements only, no page text, titles or history; can be turned off.

### 0.4.x: follow-ups
- **Done in 0.4.1: task status on screen** (`desktop_status`), which replaces the note idea below. The
  border and badge stay between calls, "finished" is shown and notified, and focus returns to the user.
- ~~**Handover badge shows the agent's latest note:** during a handover the screen shows the agent's workspace,
  so the user can't read the agent's own terminal or chat (found in the 0.4.0 live checks, where instructions
  had to go through `overlay_bubble`). The badge gains one line with the agent's latest short status, set with
  `desktop_request_screen { "request_id", "note" }` (length-capped, plain text), next to the estimate.~~
- **Done in 0.4.1: KDE Plasma backend** (pulled forward from 0.6, see [`docs/PLAN-kde.md`](docs/PLAN-kde.md)).

### 0.5.0: virtual screen and labels from pixels (built, see [`docs/PLAN-0.5.md`](docs/PLAN-0.5.md))
- `serve --virtual-screen`: headless `sway` with its own runtime directory, session bus, accessibility bus, pointer,
  focus and clipboard. `desktop_launch`, `screen list | view | launch`, `doctor` check.
- Automatic vision fallback (pulled forward from 0.7): text and icons read from the picture become elements.
- **Left for later:** Tier B (a headless Hyprland output, so windows already open on the host can be captured while hidden);
  `desktop_launch` on the host behind an allowlist; taking over a virtual screen by hand (`screen view` is view-only).

### 0.6.0: GNOME and KDE as first-class desktops
- KDE backend via KWin scripting: windows, geometry, focus, cursor position, virtual-desktop guard; verify the
  border and canvas on layer-shell.
- GNOME Shell extension: windows, geometry, focus, cursor position and the workspace guard are built and tested on
  GNOME 51. It also draws the border, status, Stop button and (after 0.6.0) the Allow/Deny card. Left: the canvas renderer for `overlay.sock`.
- `doctor` checks per desktop (extension installed? Qt a11y on? portal permission?).
- Live test rounds on a Plasma session and a GNOME session, using the same suite.
- KDE is the cheaper half (no extension, layer-shell already works); if it's ready early, ship it in a 0.3.x
  or 0.4.x point release instead of waiting.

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

### Next: more than one action at a time, and a fast loop (planned 2026-12-26)

An agent isn't limited to one mouse and one keyboard; the server's single `input_lock` and the desktop's single seat are.
Each stage ends with a **checkpoint**: everything built in it is tested together, in a private session and then on a real
desktop, before the next stage starts.

**Stage 1: parallel background actions and snapshot search**
- [x] *Lock per app.* Background actions in different apps run at the same time; in the same app they still take turns. Real
  input stays exclusive: it waits for running background actions and holds off new ones. All guards stay as they are.
- [x] *Lanes in `desktop_batch`.* One call carries several lists of background actions, one per window, which run side by
  side with one report. Without this, one agent gains nothing: its calls are handled one after another.
- [x] *Snapshot search.* Search the last snapshot by text, role and subtree without reading the app again, and return only
  the matches with enough context to tell them apart.
- **Checkpoint 1:** two agents and one agent with lanes fill in forms in several apps at once, nothing is lost or typed into
  the wrong window, Stop halts every lane, and time and tokens are measured against 0.6.0.
  *Private GNOME session, 2026-12-26: passed* with GTK3, GTK4, Qt and Firefox (2.1 s with lanes, 7.1 s one after another and
  with 0.6.0; the replies are about as long). *Real GNOME desktop, 2026-12-27: passed* with GTK3, GTK4 and Qt while the
  user typed in another window. Not tested on Hyprland, nor a handover while lanes run.
- Found on the way: Firefox on a hidden GNOME workspace reports changes up to half a minute late and sometimes ignores a
  second write to a field without an error. Pages that change their title are found again and mixed-up writes are refused,
  but a reliable way to write there is still open (stage 2, *Form fill*, reads fields back).

**Stage 2: background typing where accessibility can't**
- [x] *Terminals:* tmux, kitty and WezTerm through their own control channels, only when the user has set them up.
- [x] *Browser tabs:* Chromium and Electron through DevTools on 127.0.0.1, only on a port the user opened and named. This is
  the one exception to "zero network": loopback only, off by default.
- [x] *Form fill:* write several fields of one window in one step, each one read back.
- [x] *Longer batches* (100 steps), and moving and resizing windows.
- **Checkpoint 2:** the benchmark tasks with a terminal and a browser on a hidden workspace; the 0.6.0 suite again.
  Private GNOME session, 2026-12-27: forms in GTK3, GTK4, Qt 5, a tmux terminal and Chrome, all hidden, filled at once in
  1.1–1.3 s with every value right and the user's focus kept; two agents together; Stop ends all five; the Stage 1 checks
  pass again. A try on a real desktop and the benchmark tasks are left. Untested: WezTerm, Electron.
- Found on the way: Firefox 162 exposes no options, value or action for a closed `<select>`, so dropdowns there need a real
  click (0.6.0 has the same problem). Writes in a hidden Firefox stay unreliable; `desktop_fill` reports them as not
  confirmed. Chrome has no writable fields over AT-SPI at all; `desktop_tab` covers it.

**Stage 3: `saathi` in this repository**
- [ ] One Cargo workspace, one install, two programs. `saathi` keeps the API keys, the network and the agent loop; this
  binary keeps the screen and the input, and all safety rules. They talk over the existing socket.
- [ ] *Whole tasks in one call:* Claude Code, Codex and others hand a task to `saathi`'s fast loop through MCP, and can
  correct or stop it while it runs.
- [ ] *Act while the model is still answering:* each action runs as soon as its line arrives, on lanes where possible.
- **Checkpoint 3:** time to first action and time per step, against the same tasks driven directly over MCP.

**Stage 4: voice**
- [ ] Push to talk, then acting on what has been said so far. Try [Softfall](https://github.com/avifenesh/softfall) first and
  decide what is worth building.
- [ ] A live mode with a realtime model, if one with screen input is offered through an API.

**When there is time, in any order**
- [ ] Desktops: niri (issue #3), COSMIC, i3, labwc. Live tests on Sway (issue #1) and X11 (issue #2), scaled screens and
  several monitors on GNOME, GNOME 45-50.
- [ ] Canvas (`overlay_*`) on GNOME; an agent cursor on screen that shows where background actions happen.
- [ ] A second real pointer and keyboard where the desktop allows it (Sway, X11). Many apps ignore a second seat, so the
  virtual screen stays the answer for real input next to the user. Several virtual screens at once: test it.
- [ ] npm package.

Not planned: remote access over HTTP and running scripts inside the server. Both go against the safety model.

### Vision and scale
- ~~Automatic fallback: an empty or useless tree returns a marked screenshot~~ — done in 0.5.0.
- ~~OCR text layer (tesseract, optional dependency)~~ — done in 0.2.1 (`desktop_ocr`).
- ~~Zoom tool: a full-resolution crop of a region~~ — done in 0.2.1 (`desktop_zoom`).
- Toolkit profiles: move per-toolkit quirks out of the walker into one table; record real trees as test
  fixtures so a fix for one toolkit can't break another.
- Walker performance only where a real app needs it: stop at the token budget, bulk fetch via
  `org.a11y.atspi.Cache.GetItems`, incremental updates from AT-SPI change events.

### Release engineering (parallel track, not tied to one version)
- Release CI: crates.io publish; GitHub Releases with `x86_64` and `aarch64` tarballs and `SHA256SUMS`, wired to
  `[package.metadata.binstall]`.
- Self-hosted Arch `pacman` repository on GitHub Pages (`pacman -Syu linux-desktop-mcp saathi`); keep
  `packaging/aur/PKGBUILD` for `makepkg -si`.
- Checked `install.sh`; optional `flake.nix`.
- Launch material: 30 s Hyprland demo GIF; READMEs of both repos linking each other.

### Later
- Tier C: a secondary `wl_seat` in the main session (`--seat seat-saathi`): works on Sway today; on Hyprland via
  a `hyprpm` plugin and an upstream PR. Gives same-session windows full pointer/focus/clipboard isolation.
- Sway/wlroots workspace guard, X11 overlay.
- Non-US keyboard layouts for direct typing on the host (uinput). On wlroots and the virtual screen, the
  virtual keyboard's keymap upload (0.5) may cover this first.
- Signed releases; distro packages beyond the AUR and the pacman repo.

## Non-goals
- Per-app tree hacks for apps outside Tier 1.
- Replacing direct APIs. If an agent has a shell, editing a `.docx` with a script beats clicking through an
  office suite. This tool is for what has no API, or for when the GUI itself is the thing being tested.
- Unattended control of the user's main session without visible indication. The border and panic stop stay
  mandatory features, including for background input and the virtual screen (see the safety invariants).
- Network access, API keys or agent loops in this binary. Those live in `saathi` or other clients.

## How progress is measured
Each release reruns the live suite (`docs/TESTING.md`, round handoffs in `~/mcp-test` style) with objective
checkers. It records success, tool calls, model turns, screenshots, tokens and wall time per task, and compares
them with the previous release.

Latency is tracked per task as well: time to first action, per-step time (action → settled → next action) and
the `settled_ms` saved by `settle: "auto"`.

From 0.4 on, `BENCHMARKS.md` also compares a frontier model driving this server directly over MCP with `saathi`
driving it on a small model (Claude Haiku 5.5) and a local model, on the same tasks.

### Mapping to the stack plan
| Stack plan milestone | Release |
|---|---|
| M1 protocol v1 & primitives | 0.3.0 |
| M2 `saathi` v0.1 (exit: 5 `docs/TESTING.md` tasks end-to-end) | `saathi` only, on top of 0.3.0 |
| M3 companion canvas, events, `settle: "auto"` | 0.4.0 |
| M3b push-to-talk voice | `saathi` only, on top of 0.4.0 |
| M4 virtual screen & headless output | 0.5.0 |
| M5 vision polish, streaming STT, benchmarks | 0.7.0 + benchmarks from 0.4 |
| M7 optional live mode | `saathi` only (post-launch) |
| M6 packaging & launch | release engineering track |
