# 0.4 implementation plan (handoff)

This plan is written for a coding agent picking up 0.4 without the conversation that produced it.
Read it whole before starting. Work packages (WP) are ordered; each one is a separate branch and
pull request, mergeable on its own, with the acceptance criteria and tests listed. Where a decision
belongs to the maintainer, it is listed under **Open questions** at the end: ask, do not guess.

Background reading, in this order: `ROADMAP.md` (0.4.0 section), `docs/PROTOCOL.md` (§3 guards,
§4.2 input modes, §4.3 canvas, §5 events), `CHANGELOG.md` (0.3.0 to 0.3.2), `tests/apps/README.md`.

## Ground rules

**Build and test** (the maintainer's laptop has 5.7 GB RAM; a parallel build once froze it):

```
CARGO_BUILD_JOBS=2 nice -n 15 cargo fmt
CARGO_BUILD_JOBS=2 nice -n 15 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=2 nice -n 15 cargo test
```

Run one cargo command at a time. Every PR keeps clippy clean and all tests passing, adds tests for its
behaviour, and adds a `CHANGELOG.md` entry under `[Unreleased]`. Commits are small, imperative subject
lines, with a body saying why.

**Tool list budget:** `src/mcp/tools.rs` has a test capping the serialized `tools/list` size
(`BYTES_BUDGET`, 12650 bytes after 0.3.2) and each description at 100 characters. A new tool raises the
budget by its own size, no more; prefer new arguments on existing tools. Every new tool also needs a row
in `docs/PROTOCOL.md` §4 and an entry in `activity::classify_tool`. JSON request/response examples in
`docs/PROTOCOL.md` are executed against the server by `tests/protocol_doc.rs`: keep any you add runnable.

**Safety (non-negotiable):**
- Never kill processes by a pattern that can match your own shell (`pkill -f`, `pgrep -f` loops). Kill
  by PID, or by an exact full-path command line (`pgrep -x -f "<abs path> serve --socket …"`).
- Never touch the user's own windows, browser profiles or workspaces. Live tests run on workspace 9
  (hidden) with throwaway profiles and the apps in `tests/apps/`; a daemon under test gets
  `--allow-workspace 9`, its own `--socket`, and `LINUX_DESKTOP_MCP_STATE_DIR=<scratch dir>` so its
  overlay runs beside the user's instead of fighting it for the lock.
- Anything that switches the visible workspace, moves the real pointer or types on the visible screen
  needs the maintainer's go-ahead first (WP1's live checks do; they are listed as such).
- The test apps (and Qt popups) take focus when they open; give it back to the previously focused window
  right after launching anything.
- Do not tag, publish to crates.io or edit the AUR package: the maintainer does releases.

## Codebase map (as of 0.3.2 + the badge commit `9dd6c66`)

| Area | Where |
|---|---|
| MCP session, tool dispatch, guards, input modes | `src/mcp/mod.rs` (`ClientSession`, `dispatch_tool` → `dispatch_tool_inner` → `exec_resolved`), very large |
| Tool definitions and the size test | `src/mcp/tools.rs` |
| Name targets (`target`), `near`, `desktop_wait_for` conditions | `src/mcp/targets.rs` |
| Action journal / `desktop_review` | `src/mcp/journal.rs` |
| AT-SPI walks, actions, dropdowns, text | `src/a11y/mod.rs`, element model in `src/a11y/element_map.rs` |
| Compositor backends (windows, focus, visible workspaces, cursor) | `src/backends/{mod,hyprland,wlroots,x11,portal}.rs` |
| Real input (`/dev/uinput`), clipboard | `src/input/` |
| Activity state files, `status`, panic stop | `src/activity.rs` |
| Border and badge overlay (layer-shell, `notify-send` fallback) | `src/overlay.rs` |
| CLI (`serve`, `doctor`, `overlay`, `status`, `stop`/`resume`) | `src/main.rs` |

Facts the plan relies on:
- **Input modes:** `pointer` omitted = auto (background AT-SPI first; if refused and the window is on a
  visible workspace, focus it and use real input; on a hidden workspace refuse). `false` = background only,
  `true` = real input. `focus_for_real_input` is where auto mode falls back; it already calls
  `escalate_to_real_input` so the overlay shows the controlling border.
- **Activity states** (`activity::State`): `Idle < Background < Observing < Controlling`; the aggregate across
  server processes is the maximum. `overlay_activity` in `src/mcp/mod.rs` decides when a call counts as
  background. The overlay draws a border for observing/controlling/stopped and a teal corner badge for
  background (`overlay::paint_badge`, built-in 5x7 bitmap font).
- **Cursor takeover:** the session remembers where it last put the pointer; `desktop_cursor` reports
  `user_moved` when the real cursor is elsewhere (`cursor_report` in `src/mcp/mod.rs`).
- **Background actions** already give focus back when an app grabs it (`focus_to_restore`) and move popups
  that open on the user's workspace back to the target's (`rehome_new_windows`).
- **Known hard limits** needing real input: GTK4 check buttons (no AT-SPI action), Qt5 combo boxes (commit
  only on a real click or Enter), apps with no accessibility tree (Zed, games, canvases).

---

## WP1: screen requests and leases (the priority)

**Why.** The agent works on a hidden workspace while the user keeps using theirs. Some steps need real
input on a visible screen (the hard limits above). Today the server refuses them, and the task stops. The
user wants: the agent asks, the user approves, the screen switches to the agent's window just long enough
to do the step, then switches straight back; the overlay makes it obvious at every moment whether the user
can keep typing.

### Design

A new tool, `desktop_request_screen`. The model declares **what** it will do up front; on approval the
**server** runs those steps itself, so the lease is as short as the steps and the model is not in the loop
while the user's screen is borrowed.

```
desktop_request_screen {
  window_id,            // the agent's window (must be on a hidden workspace; else: just act)
  reason,               // shown to the user, e.g. "tick 'I agree to the terms' (GTK4 has no background route)"
  steps: [ {tool, args}, … ],   // same shape as desktop_batch actions; real-input tools only
                                // (press, double_click, type, hotkey, scroll, drag), max 10
  deadline_s?,          // only for time-bound tasks; omitted = wait indefinitely
  wait_ms?              // how long this call blocks for an answer (default 0, max 30000)
}
→ { "request_id": "r3", "status": "pending" | "approved" | "denied" | "expired" | "cancelled" | "done" | "aborted",
    "results": [ …per step, when done/aborted… ], "lease_ms": 2140, "note": "…" }

desktop_request_screen { request_id, wait_ms? }   // poll or wait for an earlier request
desktop_request_screen { request_id, cancel: true }
```

The model keeps working in the background while a request is pending. One request may be pending per
session; a second one replaces the first (the first becomes `cancelled`).

**Approval must come from the user, never from an agent.**
- Primary: an overlay prompt (layer-shell surface, amber, pulsing) showing the reason and the steps, with
  **Allow** and **Deny** buttons. The surface's input region covers only the two buttons.
- Secondary: a desktop notification (`notify-send --wait -A allow=Allow -A deny=Deny`, print the chosen
  action from stdout) for setups without layer-shell; skip silently when the notification daemon does not
  support actions.
- **While any request is pending, the daemon refuses all real (uinput) input from every session**
  (background AT-SPI input stays allowed). That is what makes a click on Allow provably the user's: no agent
  can move the pointer there. The refusal message says a screen request is waiting for the user.
- Threat-model note for the docs: an agent that also has a shell can bypass any desktop-level guard; the
  guarantee covers the MCP surface.

**Deadlines.** No deadline by default: the request waits until the user answers or the model cancels it
(e.g. changing a setting can wait). With `deadline_s` (time-bound tasks: a queue slot, a ticket), the
prompt shows a progress bar draining to auto-deny and the reason's urgency; notifications get
`-h int:value:<percent>` refreshed in place (`notify-send -r <id>`, `--print-id`) about once a second.
Expiry is reported as `expired` ("not approved in time"), never as an error to retry blindly.

**The lease** (after Allow):
1. Record the user's focused window and pointer position, and the visible workspace.
2. Overlay: solid orange border plus a countdown badge ("Agent using your screen: 3 s").
3. Focus the agent's window (this switches the workspace on Hyprland); verify it is focused.
4. Run the steps in order with the normal real-input code paths and guards; collect per-step results.
5. **Always** restore: focus the user's window, put the pointer back, confirm the visible workspace is the
   user's again. Restoration runs from a guard whose `Drop` spawns the restore task, so a panic, an error
   or a dropped connection still restores.
6. Overlay back to the badge (or idle); optional `notify-send "Done: your screen is yours"`.

**Abort on user activity.** Between steps (and during long steps where possible), if the real pointer is
away from where the lease put it, or the focused window changed to one the lease did not focus, stop,
restore, and report `aborted` with the step index. Do not read keyboards (`/dev/input`) for this: it would
be a keylogger.

**Limits.** Lease time cap 10 s by default (config `--lease-max-ms`, hard max 30 s); steps max 10; the
lease refuses steps aimed at any window other than `window_id`.

**Journal.** `desktop_review` lists each request: reason, outcome, lease length, steps run and results.

**Auto mode.** When auto mode refuses real input because the window is on a hidden workspace, the error
names `desktop_request_screen` as the way forward (one short sentence). Do not request automatically: the
model must state the steps.

### Overlay states (extends the badge)

| State | Shape |
|---|---|
| background | teal corner badge (exists) |
| request pending | badge turns amber "AGENT WAITING FOR YOUR SCREEN" + the prompt surface |
| prompt | amber pulsing border + prompt surface with reason, steps, Allow/Deny, optional deadline bar |
| lease | solid orange border + badge with the countdown |
| stopped | red (exists); the panic stop also denies every pending request and ends any lease |

The prompt needs text rendering beyond the badge's 5x7 uppercase font. Either extend the bitmap font
(lowercase, digits, punctuation) as a stopgap, or do WP5's renderer first; see Open question 2.

### Files
- `src/mcp/screen_request.rs` (new): request table (per daemon, keyed by session), state machine, lease
  runner, restore guard. Unit-test the state machine with a mock backend.
- `src/mcp/mod.rs`: tool dispatch, the uinput refusal while a request is pending, auto-mode error text.
- `src/mcp/tools.rs`: the tool definition (raise `BYTES_BUDGET` by its size).
- `src/activity.rs`: state-file fields for the pending request (reason, deadline) so the overlay can draw
  it; new states as needed (`Asking`, `Lease`) ranked above `Controlling`'s neighbours as fits.
- `src/overlay.rs`: prompt surface with a button input region, amber/countdown variants; button clicks
  are reported to the daemon over a small Unix socket (`approve.sock`, `0600`, `SO_PEERCRED` same uid)
  or by writing a response file the daemon watches.
- `docs/PROTOCOL.md` (§4.2 row + a "Screen requests" subsection), `README.md` (overlay table), `CHANGELOG.md`.

### Acceptance
- A request returns `pending` at once; the model can run background tools meanwhile; `wait_ms` blocks up
  to that long.
- Deny → `denied`; no input was sent; the overlay returns to the badge.
- Allow → the steps run on the agent's window, then focus, pointer and visible workspace are exactly what
  they were before; `done` with per-step results and `lease_ms`.
- Moving the mouse during a lease → `aborted` with the step index, restored.
- With `deadline_s: 5` and no answer → `expired` after 5 s; the bar visibly drains.
- While pending, any session's real-input call is refused; background calls work.
- Panic stop during pending or lease → denied/aborted and restored.
- Unit tests: state machine transitions, deadline expiry (tokio paused time), restore-on-drop, refusal of
  real input while pending, steps aimed at another window refused.
- Live checks **with the maintainer present** (they switch the screen): GTK4 form check box and Qt5 form
  Plan dropdown from `tests/apps/` on workspace 9, approved; one denied; one aborted by moving the mouse;
  one expired.

---

## WP2: events framework (`desktop/subscribe`)

As specified in `docs/PROTOCOL.md` §5: per-session topics, server-to-client notifications interleaved on the
same connection, best-effort with `events.dropped`. Topics in this WP: `window` (Hyprland `.socket2.sock`,
Sway IPC) and `screen` (`screen.request` state changes from WP1, so subscribed clients need not poll).
`capabilities.desktop.events: true` in the handshake. Acceptance: subscribe/unsubscribe round trip,
unknown topics dropped from the result, a slow reader does not block the daemon (test with a reader that
never reads), window events arrive for open/close/focus on workspace 9.

## WP3: event-driven settling for every action (`settle: "auto"`)

0.3.0 settles `pointer:false` actions on the target app's AT-SPI events (`events::EventWatch`). Extend it to
real-input actions' follow-up observation: return once AT-SPI and window events have been quiet ~50 ms,
capped by `settle_ms`, instead of the fixed sleep; report `settled_ms`. Acceptance: unit tests on the quiet
detector with synthetic event timings; on the test apps, mean per-step latency drops versus the fixed wait
(measure, put the numbers in the PR), and no task in `tests/apps` regresses.

## WP4: learned app profiles

As in `ROADMAP.md`: a small local file under `~/.local/state/linux-desktop-mcp/`, keyed by window class
(plus domain for browsers), entries expiring after a few weeks, measurements only (no titles, text or
history), off switch (`--no-profiles`). First measurements: app sends no AT-SPI events (use a short fixed
wait), action works only on parent/child, page build time after launch, popups that open on the wrong
workspace, Qt5-style dropdowns that need real input (so the server suggests `desktop_request_screen`
straight away). Acceptance: round-trip tests of the file format, expiry, the off switch, and a test showing
the second run on an app skips the measured wait.

## WP5: companion canvas (`overlay_*` tools)

As specified in `docs/PROTOCOL.md` §4.3: `overlay.sock` (`0600`, `SO_PEERCRED`), renderer with
`smithay-client-toolkit` + `cosmic-text` + `tiny-skia`, click-through except buttons, ownership, TTLs,
streaming bubbles, `wait: true` choices, `[Stop]` engaging the panic stop in the daemon. Reuse WP1's button
input region and click path. Largest WP; can be split (bubble + clear first, then text/image/draw).

---

## Release checklist (maintainer runs the release)
- All WPs merged, `cargo test`/clippy clean, `cargo publish --dry-run --locked` passes.
- Benchmark rerun (Firefox pages + `tests/apps` on GTK3/GTK4/Qt5, hidden workspace): no regression from
  0.3.2 (10/12), and the two hard-limit failures now succeed through approved screen requests.
- Version bump in `Cargo.toml`, `docs/PROTOCOL.md` handshake example; `CHANGELOG.md` section;
  `ROADMAP.md` release line. Tag and AUR checksum by the maintainer.

## Open questions for the maintainer
1. **Who may approve?** Overlay buttons and notification actions only (recommended), or also a CLI
   `linux-desktop-mcp approve|deny` the user can bind to a hotkey? The CLI is convenient but any agent with
   a shell could run it.
2. **Prompt text rendering:** extend the bitmap font for WP1 (fast, crude), or pull `cosmic-text` in now and
   build WP5's renderer first (slower, the canvas then reuses it)?
3. **Lease cap:** 10 s default / 30 s max, or different?
4. **One request at a time per session** (a new one cancels the old), or a queue?
5. **"Done" notification** after every lease, or only the overlay change?
