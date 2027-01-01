# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.7.0] - 2027-01-01

- Ferron window discovery, focus, workspace moves, output geometry and screenshots.
- Installable Claude Code, Codex and Antigravity plugins with a shared skill and optional same-user daemon bridge.
- Interrupted terminal input now blocks further typing until explicitly cancelled. Doctor checks GTK3 bridge settings.

### Added
- **`desktop_tab`** (off by default): read and use the page of a Chromium or Electron window through a DevTools port you
  opened and named with `serve --devtools-port`, without focus. The only network use, to `127.0.0.1`; see SAFETY.md.
- **`desktop_terminal`** (off unless `serve --terminals tmux,kitty,wezterm`): read a terminal's screen and type in it
  through the program's own control channel, without focus, also on a hidden workspace. It refuses the agent's own
  terminal, password prompts and panes it can't identify with certainty.
- **`desktop_window`**: move and resize windows, without taking focus. GNOME needs a new Shell extension: run
  `linux-desktop-mcp setup` and log out and in.
- **Batches of up to 100 steps** (lanes: 100 in total). Long successful batches report plain steps in groups; no step past
  the 20th starts after 50 s, so other input gets its turn.
- **Allow/Deny card on GNOME**: a request to use the screen now shows the same card as on the other desktops, in the top
  right corner of every monitor, instead of a notification. It has the steps, the time left and "Let it finish", takes no
  keyboard focus, and ignores clicks in its first half second. Run `linux-desktop-mcp setup` and log out and in to get
  it; until then requests keep coming as a notification.
- **`desktop_fill`**: several fields, dropdowns and check boxes of one window in one call, in the background, each read
  back from the app; `submit` presses the button only when all are right. Nothing is written if any field can't be found
  or written.
- **Lanes**: `desktop_batch` accepts `lanes`, background steps on 2-6 windows at the same time, with one report per window.
  Filling in forms in four apps took about 2 s instead of 7-8 s.
- **Snapshot search**: `desktop_snapshot` takes `query` and returns only the matches, with their row and heading, from the
  last snapshot. It reads the window again by itself after input, a title change, or a miss in a partial snapshot, and
  says so; `fresh: true` always does.

### Changed
- Background actions in different apps now run at the same time, also those of different agents. Actions on the same app
  take turns, and real input still runs alone. A call that falls back to real input checks every guard again first.
- A batch ends before its next step when the client that sent it has disconnected, or at the panic stop.
- A click by element ID on a window that moved or changed size since the snapshot reads the window again first.
- Snapshots say when they stopped at an element, node or time limit.

### Fixed
- The server died when its error log could not be written, for example on a full disk.
- **Firefox on a hidden workspace**: a page that changed its title was no longer found. Writing to a field again before
  Firefox had noticed the last write mixed the two texts; it is refused now.
- **GNOME, X11**: a request made during a handover was never shown to the user.

## [0.6.0] - 2026-12-25

GNOME works like the other desktops now, except for the canvas. Tested on GNOME 51 with one unscaled screen; reports from
GNOME 45-50, scaled screens and more than one monitor are welcome.

### Added
- **GNOME (Wayland)**: list, focus and move windows, pointer position, window events, the workspace guard and GNOME's
  own shortcuts during a handover, through a small Shell extension. `linux-desktop-mcp setup` installs it and `doctor`
  checks it. Screenshots still use the portal, and the crop now accounts for screen scaling. No canvas yet.
- **Border and Stop button on GNOME**: the extension draws the border and shows the status in the top bar, with Stop,
  Resume and Take back buttons. `Super+Shift+Backspace` is the panic stop, also where the top bar is hidden.

### Changed
- The border and badge go away 30 s after the last call, instead of 5 minutes, when the agent has only looked at a window
  and forgot to say that it is done. After a click, typing or a focus change the 5 minutes stay.

### Fixed
- **Screen lock on GNOME**: the lock could not be read for apps the desktop starts outside the login session, and input
  was allowed as if unlocked.
- **Allow/Deny notification** (GNOME, X11): GNOME hid the buttons until the notification was expanded. It now opens with
  them and stays until answered. Closing it asks again after a minute instead of at once, and a withdrawn request no
  longer leaves its notification behind.
- **Qt apps on GNOME** showed no elements, because GTK registers a second, empty accessibility app for them, and clicks
  landed one titlebar too high.

## [0.5.2] - 2026-12-24

### Fixed
- The prebuilt binary of 0.5.1 needed glibc 2.43 and didn't start on Debian 13 or Ubuntu 24.04. Releases are now built on
  Ubuntu 22.04 (glibc 2.35), and CI checks it. `cargo install` was not affected.

## [0.5.1] - 2026-12-23

### Changed
- A snapshot `filter` with a `name` also searches what is scrolled out of view, the full text of cut-off names, and field
  values. Matches print up to 200 characters.
- The observation after an action no longer keeps the `filter` of the last snapshot, which could hide what the action
  changed.
- `interactive_only` snapshots say how many texts they leave out, and later ones name the texts that are new, such as a
  confirmation message.
- After pressing something that is scrolled out of view, the observation names the texts that changed out there.

### Fixed
- **Qt5 dropdowns**: pressing an option that the app accepts but doesn't commit was reported as a success. It is now an
  error that says what the dropdown still shows.
- Opening a Qt dropdown on a hidden workspace took the keyboard focus from the user for a moment. The press is now refused,
  and the reply says to type the option's text instead.
- A `filter` that matches nothing said that the window has no elements and advised a screenshot.
- `near` failed when the text it names was itself one of the matches.
- Pressing a table row that has no action names the button inside it.

## [0.5.0] - 2026-12-22

### Added
- **Virtual screen** (`serve --virtual-screen[=1280x800]`): the agent gets a screen of its own, a headless `sway` with a
  separate session bus, accessibility tree, pointer, focus and clipboard. Your desktop isn't touched, no
  `/dev/uinput` is used, and every app is visible to real input and screenshots, so no screen requests are needed.
  It ends with the server, also after a crash. Needs `sway`. It is not a sandbox: programs run as you.
- **`desktop_launch`**: starts a program on the virtual screen (an argument list, never a shell) and waits for its
  window. Listed only when there is a virtual screen.
- **`linux-desktop-mcp screen list | view | launch`**: `view` watches a virtual screen in a window, without input or
  network.
- **Labels for apps without an accessibility tree**: a snapshot that finds nothing usable now reads the window's picture
  and lists its text (`ocr`, with `tesseract`) and icons (`ico`) as elements, marked on the attached screenshot.
  They work like others: `desktop_press` by ID or by name, `desktop_wait_for`, diffs.
- `doctor` checks for `sway`.

### Fixed
- **Firefox element positions** were shifted by the margin of its window shadow (20 px) where the compositor tiles the
  window without one, so real clicks could miss.

### Known issues
- On desktops that draw the mouse pointer into screenshots, a pointer resting on the window is listed as an icon.
- The virtual screen has been tested on Hyprland and KDE Plasma hosts only.

## [0.4.2] - 2026-12-22

### Added
- **Agent skill** (`skills/linux-desktop/SKILL.md`), built into the binary: `linux-desktop-mcp skill` prints it and
  `linux-desktop-mcp skill --install` puts it into the skill folders of your agents.

### Fixed
- **GTK3 dropdowns** (`GtkComboBox`) are really set in the background. The server reported "Selected option" while the
  app kept its old choice, and could no longer be closed.

### Known issues
- Firefox 162 no longer lists the options of a closed `<select>`, so a dropdown on a hidden workspace can't be set in
  the background there. It needs real input (`desktop_request_screen`).

## [0.4.1] - 2026-12-22

### Added
- **KDE Plasma 6 (Wayland) backend (`src/backends/kde.rs`, `src/backends/kwin_scripts/`):** native KWin 6 backend using D-Bus scripting with `callDBus` callbacks (unique token multiplexing for concurrent calls, automatic stop/unload cleanup, and `NameOwnerChanged` recovery on KWin restart), 1-based virtual desktop mapping (`"all"` for pinned windows, comma-separated for multi-desktop windows so single-desktop allowlists refuse them), `move_window_to_workspace` without switching view, `focus_window` that unminimizes and switches desktops even under extreme focus-stealing prevention, live `window.opened`/`closed`/`focused` events, `org.kde.KWin.ScreenShot2` silent capture with strict portal fallback (only on authorization/unavailable errors, never masking real capture errors), and live `org.kde.kglobalaccel` shortcut confinement (including inactive `.desktop` launchers, failing closed on read errors).
- **KDE `doctor` diagnostics & desktop entry:** added `KWin ScreenShot2`, `KGlobalAccel shortcuts`, and `Qt accessibility (KDE)` checks to `linux-desktop-mcp doctor`, plus `packaging/desktop/linux-desktop-mcp.desktop` (installed by `packaging/aur/PKGBUILD`).
- **On-screen task status (`desktop_status`):** the border and a corner badge now stay while the agent
  thinks between calls, instead of vanishing 2 s after each action. The badge shows the agent's own few
  words (`note`), else its last action in plain words (never typed text). `done: true` shows a green
  "Agent finished" badge for 20 s, sends a desktop notification, ends the agent's handover, and gives
  focus back to the window the user was in (unless they already moved on, or `stay: true`), also when the
  agent's last dialog or app has closed. After 45 s
  without a call the badge says how long the agent has been quiet; after 5 minutes, or when the client
  disconnects, it goes away. `done` is refused once if a window opened after the agent's last action (an
  options dialog after "Export"), so an unfinished task isn't announced as finished. The handover badge shows the note next to the estimate.
  A note older than 4 minutes gives way to the last action, and a busy agent is reminded to update it. On GNOME and X11 the
  notifications no longer claim the screen was released while a task is between two calls.
- **`setup` on KDE Plasma** writes the per-user desktop entry that authorizes silent screenshots on older
  KWin 6 releases, and says how to bind the panic-stop and take-back commands.

### Changed
- **The status badge finds its own place** and stays there. On Hyprland it is a slim pill inside the gap around
  windows when that gap is 18 px or more, so it covers nothing; otherwise it sits at the edge and fades under the
  pointer. It starts at the top middle (it was the top right, over close buttons and notifications), keeps clear
  of bars, and moves only if a notification or panel shows up in its spot. That is remembered per screen until
  the layout changes. `linux-desktop-mcp badge <spot>` fixes it by hand; `badge auto` goes back.
- On Hyprland, screenshots show the window underneath instead of our badge or cards (needs `grim` 1.5).
- On KWin 6.6+ the border, badge and cards are left out of screenshots and screen recordings, so they can't
  cover what a vision agent has to read.

### Fixed
- **KDE:** window positions are those of the content, not of the frame with its titlebar. Real clicks on
  accessibility elements landed one titlebar (40 px) too high.
- Screenshots wait until 500 ms after the last real input. Taken sooner, they showed dialogs still fading out,
  and agents clicked them again, on whatever was underneath.
- `desktop_focus` accepts a class or title substring with `--allow-workspace` too, like `desktop_snapshot`.
- Typing into a dialog that the agent's own click or shortcut just opened is no longer refused with
  "Keyboard focus moved"; windows that were already open still are.
- The handover badge no longer names a take-back hotkey on Plasma, where none is bound by default.

## [0.4.0] - 2026-12-22

### Added
- **Handover mode (`desktop_request_screen` `mode: "handover"`, `linux-desktop-mcp handover` / `takeback`, `screen.handover` events, escalation rule):**
  lets the user pause their own work and hand the screen to an agent for tasks that need ongoing real input, with no fixed time cap. Agents request a handover with `reason` and an updatable `estimate_s` (≤1800 s per update, 15 s grace `HANDOVER_GRACE` on expiry), or the user runs `linux-desktop-mcp handover` (asks each live daemon via `open_picker` to issue a single-use 30 s token in memory and publish `pending_picker` in `state-<pid>.json` for the overlay; only an overlay click grants, `offer_handover` verifies solely against the daemon's own in-memory issued offer so forged disk files are rejected, and user-offered handovers ask the agent for `estimate_s` within 20 s). During a handover, the screen switches to the agent's workspace without moving its window, real input is confined to the handover window and its newly-opened dialogs (blocking pre-existing sibling windows, out-of-window element/scroll/drag points, and compositor/system shortcuts — checking live Hyprland key bindings from `hyprctl binds -j` + active submap with fail-closed error handling, plus the static safety denylist across `desktop_hotkey`, `desktop_type`, and `desktop_batch`), `--confirm-before` still gates Publish/Save/Post clicks across all click/drag/fallback paths behind a one-step approval card, and pointer movement does not end the handover. Ends on `done: true`, the overlay **Take back** button, `linux-desktop-mcp takeback`, missed estimate + 15 s grace, panic stop, screen lock, session disconnect, window close, or move to a disallowed workspace — every path restores the user's workspace (falling back to a surviving window on the user's workspace if their original window closed), focused window, and pointer via `RestoreGuard` and reports `Input blocked: handover ended (<reason>)` on the agent's next real-input attempt. Emits owner-scoped `screen.handover` (`offered`, `granted`, `estimate`, `ended`) on the `screen` event topic. Adds the escalation rule: honest background refusals (radio check, address-bar submit, `pointer:false`, hidden-window focus) point to step requests vs. handover, 2 approved step requests within 5 minutes for one window add **Let it finish** to the next card and a handover hint to the second lease's result, and MCP `instructions` plus `desktop_request_screen` carry the one-sentence escalation rule.
- **`--confirm-before "Publish|Save|Post"`** (or `LINUX_DESKTOP_MCP_CONFIRM_BEFORE`): clicks on buttons with
  these labels are refused until the user approves them on the screen-request card, so an agent can't
  publish past its instructions. Labels come from the element's name; for raw coordinates (vision-only
  clients) from the accessibility element under the point on screen, else OCR (two passes, so white text
  on a coloured button reads too); keys are not gated. (A Haiku run published a video by clicking
  Next three times without looking.)
- **Canvas hover fade:** a canvas item fades to 20% while the pointer is over it (not on its buttons), so
  the user can see and click what is underneath (Hyprland: the overlay reads the cursor position while
  items are on screen).
- **Companion canvas text, image, and vector annotations (`overlay_text`, `overlay_image`, `overlay_draw`):**
  extends the companion canvas over `overlay.sock` with floating markdown text cards (`# heading`,
  `**bold**`, `*italic*`, `` `code` ``, bullets, `near_id` + `side`, `pinned` or timed, `[×]` dismiss),
  local PNG/JPEG image cards (opened with `O_NOFOLLOW | O_NONBLOCK` then `fstat` regular-file check
  rejecting symlinks/FIFOs/devices, ≤20 MiB cap, decoded with strict dimension/memory limits,
  downscaled and sent only to the local renderer, never returned to the client), and click-through
  `tiny-skia` vector annotations (`point`, `box`, `circle`, `arrow` with `element_id` or
  screen/screenshot coordinates, label, non-amber color validation, and mandatory `"agent"` tag).
- **Companion canvas bubble & `overlay.sock` (`overlay_bubble`, `overlay_clear`, `capabilities.desktop.overlayCanvas`, `overlay` event topic):**
  adds the local `overlay.sock` (`0600` in the private runtime dir, same-UID `SO_PEERCRED` check)
  served by `linux-desktop-mcp overlay` when `wlr-layer-shell` is available, reporting
  `capabilities.desktop.overlayCanvas: true` only while a renderer is actually connected (and
  returning `{"supported":false}` otherwise). Supports `overlay_bubble` (streaming text updates
  coalesced to ≤60 fps, status indicator, `"corner"` / `element_id` / `{x,y}` anchor, clickable
  choices, `[×]` dismiss, `[Stop]` engaging daemon-side panic stop directly and broadcasting
  `overlay.stop`, synchronous `wait: true` without holding `input_lock`, default 8 s / max 600 s
  TTL, 16 items/session and 2000-char limits) and `overlay_clear`. Enforces strict per-session
  ownership with disconnect cleanup, hides items on screen lock (refusing calls and restoring
  unexpired items after unlock), routes `overlay.choice` / `overlay.dismissed` / `overlay.expired`
  to the owning session over WP2's event broker, and renders canvas bubbles in a distinct cool-slate
  style with a mandatory `"agent"` tag completely isolated from WP1's screen-request prompt.
- **Learned app profiles (`--no-profiles`, `LINUX_DESKTOP_MCP_NO_PROFILES=1`):** persists compact
  per-app measurements (never titles, text, hostnames, URLs, or history) in
  `~/.local/state/linux-desktop-mcp/profiles.json` (`0600`, atomic writes, 28-day expiry), keyed by
  normalized window class (plus a salted SHA-256 hash of the domain for browsers using a per-state-dir
  `0600` random salt). Remembers apps silent for 3 consecutive background actions (still subscribing
  to their events with a 120 ms cap so any reaction resets the streak, while keeping the
  no-accessibility-events note), parent/child relative AT-SPI action handlers, young-page build time
  after launch, popups that open on the wrong workspace, pixels per scroll notch, and Qt5-style
  dropdowns that need real input (suggesting `desktop_request_screen` immediately on hidden
  workspaces).
- **Event-driven observation settling (`settle: "auto"`, `capabilities.desktop.eventSettle`):** all
  mutating tools and `desktop_batch` now accept `settle: "fixed" | "auto"` (default `"fixed"` for
  backwards compatibility). With `settle: "auto"`, the daemon watches AT-SPI change events
  (`ChildrenChanged`, `StateChanged`, `TextChanged`, `BoundsChanged`, `PropertyChange`, `Window:*`)
  and the shared compositor window-event stream from before the action: once an event arrives it
  returns after 50 ms quiet (capped at `settle_ms`, default 1000 ms), and if no event arrives it
  waits at least the fixed default (150 ms, capped by `settle_ms`). Background `pointer:false` steps
  keep their 0.3 `EventWatch` settle and observe immediately with no extra sleep. Reports
  `settled_ms=<N>` and falls back to fixed settling when `eventSettle` is `false`.
- **Events framework (`desktop/subscribe`, `desktop/unsubscribe`, `capabilities.desktop.events: true`):**
  per-session opt-in event subscriptions interleaved with JSON-RPC responses on the same socket or stdio
  connection as `notifications/desktop/event`. Supports the `window` topic (`window.opened`,
  `window.closed`, `window.focused` via Hyprland `.socket2.sock` and Sway IPC `SUBSCRIBE ["window"]`,
  started lazily only while subscribed) and the `screen` topic (`screen.request` state transitions,
  delivered only to the owning session so subscribed clients need not poll). Unknown or unsupported topics
  are omitted from `result.topics`; slow readers never block the daemon or other sessions and receive
  `{"type":"events.dropped","count":N}` once they catch up.
- **Screen requests and leases (`desktop_request_screen`, `--lease-max-ms`):** when an agent working on a
  hidden workspace hits a real-input limit (GTK4 check buttons, Qt5 combo boxes, apps without an
  accessibility tree), it declares the reason and up to 10 real-input steps up front (with optional
  `deadline_s` for time-bound tasks). The call returns `pending` immediately so background work continues,
  and while any request is pending the daemon refuses all real (`/dev/uinput`) input from every session
  while background AT-SPI calls stay allowed. Steps are confined to the requested window: steps aimed at
  another window, element IDs from another window's snapshot, and raw coordinates outside its rect are
  refused.
- **Interactive overlay prompt & shared `cosmic-text` + `tiny-skia` renderer:** the overlay now renders
  status badges and the Allow/Deny prompt card with `cosmic-text` + `tiny-skia` (shared base for the
  0.4 companion canvas), pulsing amber border + amber badge while asking, input region restricted to the
  Allow and Deny buttons, draining progress bar for time-bound requests, solid orange border + countdown
  badge during an approved lease, and `notify-send --wait -A allow=Allow -A deny=Deny` fallback without
  layer-shell. Approved leases run server-side with automatic abort on pointer movement, focus change, or
  panic stop, always restoring the user's focused window, pointer position, and visible workspace via a
  drop guard, and record every request in `desktop_review`. Auto-mode hidden-workspace refusals now point
  to `desktop_request_screen`.
- **Background work badge:** work the user cannot see (background AT-SPI input, any call on a window on a
  hidden workspace, calls that read no screen) publishes a new `background` activity state. The overlay shows
  a small teal "AGENT WORKING IN BACKGROUND" pill in the top-right corner of each output instead of the
  orange border, so the user knows they can keep typing and clicking. Real input (including auto mode
  falling back to it, and batch steps) still shows the orange border; reading a visible window stays blue.
  `status` / `--waybar` report `background`.

### Fixed
- **Hidden Firefox, YouTube's upload dialog:** a name target matching several elements now tries the
  on-screen, enabled ones first. The dialog keeps a hidden second "Next"; pressing that one is why the
  dialog "did not advance" in the background. A background press on a radio button is checked: when the
  page ignores it (YouTube's Visibility radios, at times) the press says so and asks for a real click,
  instead of reporting success.
- **Address bar submit (`desktop_type` with `submit:true`):** the address replaces the bar's text
  instead of being appended to the current URL; a suggestion is opened only when it names the typed
  address (a stale row from the previous query opened a wrong page); Firefox's result rows, which only
  offer `select`, are opened through their children's `clickAncestor`; the list gets up to 3 s and one
  rewrite (Firefox drops the first query of a new window). A hidden Firefox lists suggestions only when
  its address bar already had focus (a new window, an error page); otherwise the error now says the
  address is in the bar and gives the one-step screen request that presses Enter.
- **Name targets honour `window_id`:** before any snapshot, a press naming `window_id` searched the
  focused window (the user's terminal) instead.
- **`--confirm-before` let a Save click through in vision mode:** the agent had clicked Next three
  times at the same spot, so the pointer rested on the button when it became Save; screenshots include
  the pointer and the button changes colour on hover, so OCR read "k@h". The gate now moves the pointer
  just off the box it reads (the click moves it back), adds a one-line OCR pass of a tight crop around
  the point (page-layout OCR reads nothing on YouTube's dark-mode pill buttons), checks every named
  element under the point rather than the smallest one, and still runs OCR when the accessibility tree
  names nothing gated. Reproduced and verified on YouTube Studio's Save button.
- **Fewer, steadier screen leases:** a lease starts once the pointer has been still for 0.3 s after Allow
  (three leases of one run aborted on the hand still moving from the click); an element scrolled out of
  view is scrolled in through AT-SPI before the real click instead of refused (an agent had asked for a
  lease just to scroll); a dialog the app opens within 4 s after the screen went back is moved to the
  agent's workspace and the user's focus restored (a slow file picker opened on the visible workspace);
  a screen request on a visible window is accepted when a step is a `--confirm-before` click, so vision
  clients can get gated clicks approved.
- **File pickers from a hidden workspace:** after its last step a lease keeps the window shown (up to 1.5 s)
  until the app opens or closes a window (Firefox dropped its file picker when the screen went back 0.3 s
  after the click), names the windows the app opened, allows `desktop_wait_for` steps, and sends keys to a
  same-app dialog that took focus. Checked live: click, Ctrl+L and the path in one lease, then the picker's
  Open button in the background picked the file.
- **Lease steps click for real:** a press on an element inside an approved screen lease is a real pointer
  click at the element's position re-read after the window is shown, not its AT-SPI action (Firefox
  opens file pickers only on a real click, and positions read while the window was hidden can be stale).
- **Page text in snapshots:** leaf web `<div>`s are listed with their text on the cache path too, so
  confirmations and validation messages ("Your response has been recorded.") are readable without a
  screenshot.
- **Address bar submit in the background:** `desktop_type` with `submit:true` into Firefox's address bar
  opens its first suggestion (what Enter does) instead of failing; an empty tab's snapshot says to type
  an address there rather than "may still be loading".
- **Web tiles that only expose `select`:** a background press on an element whose best action is
  `select` first runs a real click on a child covering it (Google Forms' "Blank form" tile opens on its
  preview's click; `select` did nothing). List rows without such a child are selected as before.
- **Screen request steps** accept short tool names (`press` for `desktop_press`).
- **Canvas over approval prompts:** canvas items are hidden while a screen-request card is showing,
  so an agent can't cover the card's reason or steps with its own text while the click lands on Allow.
- **Profiles for runtime classes:** windows whose class names a runtime rather than an app (`python3`,
  `java`, `electron`, `wine`, …) get no learned profile, so one PyQt or Swing app's measurements are
  not applied to every other app on that runtime.
- **Dropdown hints:** pressing a dropdown with an action it lacks (e.g. `action: "select"`) now says to
  `desktop_type` the option's name into it, and both dropdown hints say this works in the background
  (a 0.4 benchmark run gave up thinking it needed focus).

## [0.3.2] - 2026-12-20

### Added
- **Dropdowns in the background:** `desktop_type` into a non-editable dropdown (`<select>`) selects the option
  with that name (exact, else the only one containing it) through the list's AT-SPI `Selection`, verified;
  a miss lists the options. Firefox's own `select` action on an option returns true but changes nothing.
- **Off-screen page elements:** name-target and wait walks keep web-document elements outside the visible area
  (scrolled away, or not laid out on a hidden workspace), and press them through AT-SPI without scrolling. They
  are never clicked at coordinates. Snapshots say how many page elements lie outside the view.
- **`desktop_review`: a text action journal.** The server records each input action of a session (what was
  asked, how it ran, the target's state before it, the windows before it). `desktop_review` lists the actions
  since the last review with each target's state now (text, value, checked, selected option, renamed, gone),
  windows opened/closed/retitled after each action, which window keys went to, failures, and what appeared
  inside the window since the first reviewed action (an in-page panel, a message). One text call after a task
  instead of screenshots; it shows side effects such as an accidental "Bookmark this page" press.
  After 3 input actions without a review, one reply carries a one-line hint naming it.
- `target.near`: among several matches, pick the one closest to an element mentioning this text (same row
  first), e.g. `{name: "Details", role: "btn", near: "Order #4821"}`.
- `serve --vision-only` (or `LINUX_DESKTOP_MCP_VISION_ONLY=1`): snapshots carry only a screenshot and input
  takes only coordinates, for apps without a usable tree or to compare with classic screenshot agents.

- `desktop_get_text` on an element without text of its own (a table row, list item, card) adds `contents:`, its
  descendants' names in order, so a row's updated cells can be read.

### Fixed
- Firefox reports no actions for an off-screen element until asked once: an empty action list is re-read once.
- Dropdown selection retries once: Firefox fills a dropdown's option list lazily.
- Status messages (`role="status"`, AT-SPI role 54 `status bar`, missing from the role table) are listed
  with their text, e.g. a form's "Account created... Confirmation code" line.
- Name targets match the full name, not the 40-character display cut ("Confirmation code" was cut off).
- GTK3 lists and other containers that manage their descendants (child count -1, rows never cached) were
  walked as empty: the cache walk now falls back to the live tree for them.
- **Native lists scrolled out of view:** rows outside a GTK3/GTK4/Qt list's viewport are now reached by
  `target` lookups (pressed in the background, read with `desktop_get_text`), and the snapshot counts them.
  GTK3 marks such rows not-showing; Qt reports its scroll areas as plain fillers. With no geometry, `near`
  now prefers the match in the anchor's own row of the tree (the walk is breadth-first).
- **GTK4 dropdowns (`GtkDropDown`) in the background:** `desktop_type` opens the popup, selects the option
  and commits it with the popover's `default.activate`, then checks the dropdown shows it. A non-matching
  option leaves the popup closed and lists the options.
- **Content added while a window is on a hidden workspace:** GTK4 never lays out a tab page shown there
  (every child 0x0) and GTK3 never maps or allocates new widgets (not showing, default 1x1). Such named
  elements are now listed (background press and `desktop_get_text` work; pointer clicks are refused: they
  have no position). An inactive tab's content stays hidden (it keeps its real size).
- A background action never leaves the user's screen switched: when the app takes focus (Qt opens combo
  popups as new windows, which Hyprland focuses), focus goes back to the user's window, with a note.
- `desktop_wait_for` accepts `target` together with `window` (the window scopes the element).
- A window asked for by a title it had earlier (apps retitle: "Account" -> "LOADED") resolves to that window,
  with a note.
- Ordinary snapshots skipped the wait for a young page and listed off-screen page elements since `df19a98`
  (a parameter renamed from `wait_young` to `for_targets` kept its old value).
- **Role table complete:** all 130 AT-SPI roles are named (58 were). An unnamed role id dropped its elements
  from cache walks in every app: list boxes, notifications, info bars, terminals, tool bars, logs, forms...
- **Name targets search the snapshot's window** in auto and background mode (only `pointer: true` searches the
  focused window). They searched the focused window before, so with a terminal focused, `target: {name:
  "Bookmarks"}` found nothing in the snapshotted Firefox. A dialog the same app opened and focused is searched
  too, and a closed snapshot window falls back to the focused one. The error names the window searched.
- Name-target and wait walks skip the young-window page wait: each poll took ~3 s on a fresh page (4.4 s per
  lookup on about:blank, now ~0.1 s plus the action's settle).
- A Firefox window with no accessibility tree gets a hint in snapshots and target errors: Firefox starts its
  accessibility support only after one of its windows has had focus, unless launched with
  `GNOME_ACCESSIBILITY=1` (2 of 5 launches without focus stayed unregistered for 25-40 s; 3 of 3 with the
  variable registered). `doctor` mentions the variable.

## [0.3.1] - 2026-12-19

### Added
- **Auto input mode (the default when `pointer` is omitted):** press, type and element focus try the AT-SPI
  path in the background first. When the app refuses it, the window is focused (only on a visible workspace),
  the focus is verified, and the real click or keys follow in the same call, so the agent no longer needs a
  second call after a `pointer:false` refusal. The reply says which path ran. `pointer:false` stays
  background-only; `pointer:true` is real input.
- Element IDs that never appeared in the session's output are refused (a guessed `e289` once pressed
  "Bookmark this page").
- Keystrokes are refused when keyboard focus moved to another window since the session last focused or
  clicked one (a Ctrl+W once reached a terminal the user had switched to).
- A snapshot of a window with no usable accessibility tree (Zed, games, canvases, Electron apps without
  `--force-renderer-accessibility`) on a visible workspace attaches a screenshot in the same call, unless
  `include_screenshot` was given. Saves the agent a second call (~60 ms on the server instead of a model turn).

### Fixed
- **Firefox crash:** action names are read with `NActions` + `GetName(i)` only, never `GetActions`. Firefox
  aborts on `GetActions` for some native menu items: a background press on Bookmarks > Manage Bookmarks crashed
  it 4 of 4 times through the daemon and 2 of 2 with a bare `gdbus` call, while `GetName(0)` never did.
- `desktop_focus` accepts a class or title substring for `window_id`, like `desktop_snapshot`.
- A pointer press on a text field (entry, editable combo box) clicks it instead of running its AT-SPI action,
  so the caret and keyboard focus land there for typing (Antigravity's message box ignored the action).
- Press accepts elements whose only action is `select` (Antigravity's model menu items).
- `desktop_type` `submit` with `pointer:false` only presses a button named exactly Search, Submit, Go, Send, OK
  or Find: a prefix match pressed Firefox's "Search and manage tabs" when submitting the address bar, which has
  no submit button (it needs a real Enter).

## [0.3.0] - 2026-12-19

Protocol v1 and background primitives (several clients at once, input that doesn't move the pointer or the
focus). See `docs/PROTOCOL.md`. Tested live in round 4 (GTK3, GTK4, Qt, Firefox, Chrome) and on a second Arch
machine.

### Fixed (round 4 live testing)
- **Security:** closed two `--allow-workspace` bypasses: `desktop_focus` with `window_id` and `pointer:false`
  now enforces `focus_block_reason` (only element-targeted focus is a background call), and element-targeted
  `pointer:true` input (`desktop_press` before combo/AT-SPI `DoAction`, plus `double_click`/`long_press`/`drag`/
  `scroll`) now checks `check_target_window` so disallowed-workspace elements cannot be activated while an
  allowed workspace has focus.
- **Border / status:** blocked `desktop_batch` calls (`--read-only`, panic `STOP`, session lock, disallowed
  workspace) and blocked `pointer:false` calls no longer flash the border orange (`controlling`); active
  `pointer:false` calls now attribute the target window's class instead of the focused window's class.
- **Firefox & Chrome `pointer:false`:** `list_actions` falls back from `Action.GetActions()` to `NActions` +
  `GetName(i)` when `GetActions()` returns empty or keybinding-clobbered tuples (`at-spi2-atk` static-buffer
  bug affecting both Firefox and Chromium), and `PREFERRED_PRESS_ACTIONS` now includes `check` and `uncheck`.
- **Qt5/Qt6 Unicode `EditableText.InsertText`:** passes UTF-16 code unit count when the app's AT-SPI
  `ToolkitName` is `Qt` (fixing adjacent-memory over-read garbage on multi-byte Unicode) while keeping UTF-8
  byte length for GTK3/GTK4.
- **Background session continuity:** post-action `observe`, `expect` after a `pointer:false` batch step, and
  read-only `desktop_get_text` / `desktop_wait_for` on a pinned `window_id` now stay on the background window
  instead of jumping to and clobbering `window_key` with the focused window.
- **Diff & latency:** toggling `coords` (`desktop_snapshot(include_screenshot:true)` followed by
  `observe("diff")`) no longer reports every unchanged element as modified (`~`), and post-action `observe`
  subtracts `action_settle_ms` from `settle_ms` so the waits do not stack.

### Added
- Event-driven settle for `pointer:false` actions: the daemon listens to the target app's AT-SPI events from just
  before the action and continues once the app has reacted and gone quiet (80 ms, max 1.5 s). An action the app
  ignored is reported ("the app sent no accessibility events") instead of failing silently. The note asks to
  check the effect before retrying, since Firefox on a hidden workspace and Qt menus never send events.
  `action_settle_ms` still forces a fixed wait.
- Snapshots of a Firefox window in its first 15 s wait (up to 3 s) until its page has content and two walks
  agree: right after launch the page is missing, then briefly lists label text beside unnamed fields. A page
  still empty after that gets a "may still be loading" hint.
- `desktop_type` `submit: true` presses Enter after typing. With `pointer:false` (no keys) it presses the form's
  Search/Submit/Go/Send/OK/Find button found near the field instead, and fails clearly if there is none.
- A `pointer:false` press on an element with no usable action runs the action of a child or parent that covers
  the same spot (web pages often put the handler on a nested element), reported as e.g. `click (on child)`.
- `desktop_scroll` sends at most 10 wheel notches per call (was 60, which skipped several screens) and
  reports how far the content really moved, measured from elements before and after, since a notch
  scrolls a different distance in each app and site. It also says when nothing moved (end of the area).
- A name target matching elements of different roles (Firefox's "History" menu and a page's "History" link) is
  refused with the candidates listed instead of pressing the first. Same-role duplicates still use the first.
- Tool descriptions say what `pointer:false` does (background AT-SPI action, no mouse, keys or focus; typing
  sets the value without keystrokes) and suggest name targets over guessed element IDs (small-model test).
- Qt popup menus (Dolphin's context menu, `QMenu`) appear in snapshots: Qt creates them as children of the
  application without listing them, so the daemon follows each snapshotted app's `showing` events and walks the
  popups it is showing together with the window. Their items are placed on the popup's real window (Qt reports
  them at its own guess of the position). Qt keeps the menu open after a background press of an item.
- Background actions whose app opens a popup or dialog as a new window on another workspace (Hyprland places
  new windows on the visible one, i.e. over the user's work) move that window to the target window's workspace
  and say so in the result.
- Firefox text blocks (`<pre>`, `<div>` text) appear in snapshots as static text, so page output can be read
  without screenshots or the clipboard.

### Fixed (review of protocol v1)
- Workspace guard: windows on hidden workspaces no longer block a click at a point they cover (a click in the
  gap between tiles was refused because of a window on another, hidden workspace).
- `expect: {target, state: "disappears"}` on a target that matched nothing before the action now fails with a
  hint (it passed vacuously; e.g. a dialog title given as `target` instead of `window`). The `desktop_batch`
  example used that pattern and now uses `window: {title}`.
- Round-4 design follow-ups: `desktop_press` (pointer input) uses Qt's "Show Menu" action on menu roles; Firefox's non-modal
  chrome banners (e.g. "You're signed out") no longer scope snapshots as if modal; after
  `desktop_type(replace: true, pointer: false)` the caret moves to the end so later typing appends (GTK3 reset
  it to 0); snapshots of (almost) empty accessibility trees explain why and what to do instead (Electron
  `--force-renderer-accessibility`, or screenshot + OCR).
- Firefox windows on a hidden workspace: the page was missing from snapshots (only the toolbar was listed),
  because Gecko clears `SHOWING` on every tab while hidden. The active tab is now found by matching its
  document name to the window title, so background input works on hidden browser windows.
- `pointer:false` name targets without `window` now search the session's snapshot window (they searched the
  focused window, so background input by name only worked with an explicit `window`).
- `pointer:false` press, focus and type wait `action_settle_ms` (default 400) after acting: back-to-back
  AT-SPI actions were silently dropped by apps (gnome-calculator) while each reported success.
- `setup` accepts `--read-only` and `--allow-workspace <NAME>` (repeatable) and passes them to the installed
  daemon, so an always-on daemon can be restricted from the start.

### Added
- Protocol v1: `initialize` returns `desktopProtocol: 1` and a `capabilities.desktop` block (`backend`,
  `readOnly`, `allowedWorkspaces`, `backgroundInput`, `cursorQuery`, and the not-yet-available flags as
  `false`). Error prefixes in PROTOCOL.md §3 are frozen, including the new `Unknown element:` and
  `pointer:false refused:`.
- Concurrent socket sessions: one isolated `ClientSession` per connection (own `eNN` ids, diff baseline and
  screenshot transform), at most 32 (`Too many sessions`), no idle disconnect, a 10 s timeout only once part of a
  line has arrived. `ping` is accepted at any time. Mutating tools and whole batches serialize on one `input_lock`;
  read-only tools run in parallel.
- `pointer:false` on `desktop_press`, `desktop_focus` (`Component.GrabFocus`) and `desktop_type`
  (`EditableText.SetTextContents` with `replace:true`, else `InsertText`): background input through AT-SPI with no
  uinput events, keystrokes or clipboard. `desktop_focus` and `desktop_type` gain `element_id` / `target`;
  `desktop_type` gains `replace`.
- `desktop_press` takes an optional `action` and chooses the AT-SPI action by name (`click`, `press`, `activate`,
  `jump`, `open`, `toggle`, with `Selection.SelectChild` for list items) instead of `DoAction(0)`.
- `desktop_cursor` (read-only): compositor cursor position next to the last position the agent placed the
  pointer, with `user_moved` so a client can detect a human takeover. Hyprland and X11 (`xdotool`); other
  backends answer `supported:false`.
- `linux-desktop-mcp setup [--print] [--no-enable]`: writes the systemd user unit for `serve --socket`, enables
  it, and checks `/dev/uinput` access. `doctor` also reports whether a daemon answers on the socket (and its
  `desktopProtocol`) and whether `saathi` is on `PATH`.
- `tests/protocol_doc.rs` runs the `json request` / `json response` examples in `docs/PROTOCOL.md` against an
  in-process daemon, so the spec cannot drift from the implementation.
- The state file and `status` / `--waybar` show which client is observing or controlling (`saathi controlling
  (thunar)`).

### Changed
- `McpServer` is now a `SharedDaemon` (backend, AT-SPI connection, `input_lock`, activity, guards) plus a
  per-connection `ClientSession`. Element ids from another session or an old snapshot fail with `Unknown element:`.
- `tools/list` grew to 17 tools; `desktop_focus` no longer requires `window_id`.

### Security
- `pointer:false` input is still input: it takes the `input_lock` and is refused by the panic stop, the session
  lock and `--read-only`, and it shows as *controlling* in the border and `status`.
- With `--allow-workspace`, `pointer:false` actions are checked against the window that owns the target
  element, not the focused window, so background mode cannot bypass the allow-list.
- `pointer:false` refuses (with no input sent) when the element lacks the needed AT-SPI interface, and never
  writes to `password text` elements.

## [0.2.1] - 2026-12-09

### Added
- `desktop_zoom` (read-only): full-resolution crop of a screen or screenshot region with optional `2x`/`3x` nearest-neighbour upscaling and `max_width` cap; preserves the stored `coord_space:"screenshot"` transform.
- `desktop_ocr` (read-only, optional `tesseract` CLI): OCR visible text in the focused window, a named window, or a region (`--psm 11 tsv`, confidence filter default 60, private `0600` temp image), returning compact screen-coordinate lines (`o1 "File" @x,y wxh`). `doctor` reports `tesseract` as an optional check.

### Security
- Lock-screen guard: all mutating input and focus tools (including each step of `desktop_batch`) are refused while the session is locked (detected via logind `LockedHint` with `/proc` screen-locker detection for `hyprlock`/`swaylock`/`gtklock`/`waylock`). Read-only tools stay allowed; `doctor` reports the session lock state.
- `desktop_get_text` never reads the contents of password fields, even when a toolkit exposes them unmasked.
- Added SECURITY.md with private vulnerability reporting.
- Pixel captures of a window on a workspace that isn't on screen are no longer silently wrong:
  `desktop_ocr` refuses with the reason, and `desktop_snapshot` keeps the tree but omits the
  screenshot (previously both captured whatever was visible at that position, i.e. another app).

### Changed
- The GitHub repository is now `Mayaskara25/linux-computer-use-mcp` (old URLs redirect). The crate,
  binary and package keep the name `linux-desktop-mcp`.

## [0.2.0] - 2026-12-09

### Added
- Name targets: `target {name, role, nth, exact, timeout_ms}` accepted wherever `element_id` is (press,
  double_click, long_press, scroll, get_text, `from_target`/`to_target` for drag, and inside `desktop_batch`),
  resolved from a fresh scoped walk so a batch can span a dialog opening. Misses retry, then list candidates.
- `desktop_wait_for` (read-only): wait for a target or window to appear, disappear, be enabled/focused or hold a
  value; also usable as a batch action.
- `desktop_batch` per-action `expect` (same conditions): an unmet expectation stops the batch with the step, the
  last state seen, completed steps and the current UI. New `stop_on_error` option (default true).
- `serve --allow-workspace <name>` (repeatable) and `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES`: refuse input unless
  the focused window is on an allowed workspace; `desktop_focus` may only target windows there.
- `desktop_batch` `step_delay_ms` (default 60 ms, 0-2000) between actions for slow toolkits.
- `call --image-out <file>` saves returned screenshots so CLI agents can open them.
- Screen-in-use border overlay (blue observing, orange controlling, red stopped), `status [--waybar] [--follow]`
  for bars, and the `stop` / `resume` panic switch checked before every mutating action. `doctor` reports
  overlay support and stop state.
- Snapshots: static text (label, paragraph, static, caption) at lowest priority; entry and combo values read
  via `GetText`; sliders shown as a percentage of their range; selected tabs and items marked.
- Live test plan in `docs/TESTING.md`.

### Changed
- Pointer input glides to the target in four steps with a 30 ms hover settle before clicks, long presses and
  drags (fixes hover-only controls such as libadwaita tab close buttons).
- Scrolling sends one wheel notch at a time (single large `REL_WHEEL` events were ignored).
- Drags pause after the press and before the release (Swing/Logisim drag and drop).
- Snapshot diffs reset to a full view when the modal scope changes; the status class shows the window class
  instead of an id; the CLI ignores broken pipes.
- `desktop_press` tool description notes that GTK popups can swallow the first click, and recommends
  `expect {state:"focused"}` before typing in web content.
- `desktop_type` adds `warning: no editable element has focus; text may have gone nowhere` when elements are
  focused but none can take text (one AT-SPI2 cache read, no walk); it still types.

### Fixed
- B7: elements scrolled out of a list or scroll pane (GTK4 keeps recycled rows in the tree, with extents under
  the header bar) are no longer reported; elements are clipped against the nearest scroll container and the
  window, and recycled rows left in the AT-SPI cache are discarded.
- B8: selecting an item of a GTK3 combo-box popup by `element_id` or name target no longer clicks (the popup's item
  rects are relative to the popup surface). It runs the item's AT-SPI2 `click` action, falling back to keys
  relative to the highlighted item, then re-reads the combo and fails if it does not show the requested item.
  Popup items above the combo (negative coordinates) are no longer dropped from the tree.
- Qt child dialogs: name targets and snapshots clicked at the wrong offset (main-window origin instead of the
  dialog's) when the dialog was not yet the focused window; each toplevel of an app now uses its own origin (read
  from its own screen extents when the compositor has not listed it yet), and a dialog's snapshot no longer
  includes the main window's menu bar.
- Modal scope no longer hides an open dropdown (menu / combo popup items) that the toolkit does not tag as part
  of the dialog.
- `desktop_focus` on the window that was just snapshotted keeps the screenshot transform (`coord_space:"screenshot"`).
- `text_format:"verbose"` keeps values and state flags (`="value"`, `[checked]`, `[expanded]`, `[collapsed]`).
- GTK4 table rows and cells (nautilus list view) are mapped and named from their child labels.
- Gecko: pruned on `VISIBLE` only (it rarely sets `SHOWING`), skipping background tabs; entry and combo values
  are read with a character-count-clamped `GetText`.
- Hyprland 0.57+ Lua configs: `desktop_focus` falls back to `hl.dsp.focus()`, and window selectors are
  validated before interpolation.
- Roles are read from the numeric `GetRole` (GTK4 reports `tab` and `text box`); `SENSITIVE` counts as enabled;
  unnamed editable text views stay inputs; maximum depth raised from 24 to 40; libadwaita alert dialogs
  (no `STATE_MODAL`) scope snapshots.

### Known limitations
- B9: in a GTK file chooser the first click on *Save* after typing a name with completions only dismisses the
  completion list (GTK popup grab). Click again or press `Return`.
- Popup menu items other than combo-box items may be reported at the wrong screen position on GTK3/Wayland.
- Logisim-evolution only accepts file names made of letters, digits, `.` and `_`.

## [0.1.0]

Initial release: MCP server and warm UNIX-socket daemon for Linux/Wayland using live AT-SPI2 accessibility
trees and `/dev/uinput` input, with Hyprland, Sway, X11 and portal backends, Set-of-Mark screenshots,
`desktop_snapshot` with stable element IDs and diffs, `desktop_batch`, `doctor`, an AUR PKGBUILD and CI.
