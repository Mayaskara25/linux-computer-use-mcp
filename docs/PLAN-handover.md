# Handover mode: implementation plan (handoff)

For a coding agent picking this up without the conversation that produced it. Read it whole first, then
`docs/PLAN-0.4.md` (ground rules, codebase map) and `docs/PROTOCOL.md` §4 (`desktop_request_screen`). Work
on one branch, `handover`, from `main`. Where a decision belongs to the maintainer it is under **Open
questions**: ask, do not guess.

## Why

Today an agent working in the background (`pointer:false`, hidden workspace) that needs real input asks with
`desktop_request_screen`: the user sees an Allow/Deny card for a few declared steps, and the lease runs them
(max 30 s) and gives the screen back. That is right for one or two clicks. For a task that needs real input
throughout (a web editor that ignores accessibility actions, a file picker, a game), the cards come every few
seconds and the user can't do anything else anyway.

**Handover** is the user deciding to pause their own work and let the agent finish on screen: the agent's
window is shown and focused, the agent uses real input without asking per step, and when it is done the user
gets their window and workspace back. Either side can start it; only the user can grant it; the user can
take the screen back at any moment.

## The time model (maintainer's decision, not a cap)

No fixed cap and no countdown bar. How long a task takes depends on the app and the page, so:

- The agent **states an estimate** (`estimate_s`) when it asks for a handover, or right after the user hands
  over on their own.
- The agent **updates the estimate** while it works, whenever the app's responses change its view of the
  remaining work (`desktop_request_screen {"request_id", "estimate_s"}`). Each update replaces the remaining
  estimate; it can go up or down.
- If the estimate runs out with no update, the overlay shows "agent's estimate passed" for a short grace
  (15 s). Without an update in that time the handover ends and the screen goes back to the user. This is
  the only automatic end: an agent that keeps updating keeps the screen, an agent that stalls or forgets
  loses it.
- One update may set at most 1800 s (sanity bound on a single value, not a cap on the handover).
- The overlay shows the estimate as text ("agent estimates ~3 min left, updated 20 s ago"), not as a draining
  bar.

Only handover uses estimates. Step leases (`steps`) keep their current short cap (`--lease-max-ms`).

## User-facing behaviour

**Agent asks (background → visible):** `desktop_request_screen` with `"mode": "handover"`, `reason`,
`estimate_s` (no `steps`). The amber card shows the reason, the estimate and the buttons **Hand over** /
**Deny**. A normal step request that also carries `estimate_s` shows a third button, **Let it finish**,
which approves it as a handover instead of the listed steps.

**User offers (hotkey):** `linux-desktop-mcp handover` (bind it to a key in the compositor, documented with a
Hyprland example) shows a card listing the connected agent sessions that have a session window (client name,
window, last action). Clicking one grants it the handover. **The command itself grants nothing**: any process
of the user could run it (the same reason there is no `approve` CLI), so the grant is always the overlay click.
The agent learns of the grant from the `screen` event (`screen.handover`) and from a note on its next tool
result, which asks it to send `estimate_s` within 20 s (else the handover ends).

**During a handover:**
- Shown on screen: the controlling border plus a badge "AGENT HAS THE SCREEN · ~N min left (estimate)" and a
  Take back button (input region = that button only).
- The agent's real input goes to its window without screen requests. Input aimed at any other window, focus
  changes to other windows, and workspace switches stay refused (same checks as a lease).
- `--confirm-before` still applies: a gated click (Publish/Save/…) is refused with the usual message and needs
  its own one-step request, approved on the card, even during a handover.
- Background (`pointer:false`) calls keep working as before.

**Ends when** (any of these; all restore the user's focused window, workspace and pointer position through the
existing `RestoreGuard` path, then notify "Agent finished" or the reason):
1. the agent calls `desktop_request_screen {"request_id", "done": true}`;
2. the user presses the take-back hotkey (`linux-desktop-mcp takeback`: safe for anyone to run, it only ends
   handovers), clicks Take back, or moves the pointer away from where the agent last put it (existing
   `pointer_moved_away` rule, so grabbing the mouse is enough);
3. the estimate plus grace passes without an update;
4. panic stop, screen lock, the agent's session disconnecting, or its window closing.

After the end, the agent's next real-input call gets `Input blocked: handover ended (<reason>)`, so it knows
to continue in the background or ask again.

## Where it goes (codebase map)

| Part | Where |
|---|---|
| Request kinds, approval, lease runner, restore | `src/mcp/screen_request.rs` (`ScreenRequestManager`, `validate_steps`, `run_lease`, `RestoreGuard`, `pointer_moved_away`) |
| Session flag letting real input through | `ClientSession::in_screen_lease` in `src/mcp/mod.rs`; add a separate `handover` state so `check_confirm_gate` (skipped inside step leases) still runs during a handover |
| Tool schema and size budget | `src/mcp/tools.rs` (`desktop_request_screen`; new args only, no new tool; raise `BYTES_BUDGET` by the added bytes) |
| Overlay state, card, badge | `src/activity.rs` (`PendingPrompt`, `ActiveLease`: add the estimate fields), `src/overlay/mod.rs` and `render.rs` (`PromptButton` gains `Handover`; badge text; Take back button) |
| Approve path from the overlay | `approve-<pid>.sock` + `send_approval` in `screen_request.rs` (extend the message with the chosen kind) |
| Events | `src/mcp/events.rs`, `screen` topic: `screen.handover` states `offered`, `granted`, `estimate`, `ended` |
| CLI | `src/main.rs`: `handover`, `takeback` subcommands, same state-dir handling as `stop`/`resume` |

## Work items, in order

1. **Daemon:** `mode: "handover"` requests (validation: `reason` and `estimate_s` required, no `steps`; the
   window must be on an allowed workspace), the handover state machine (pending → active → ended with
   reason), estimate updates and expiry with grace, `done: true`, all end conditions above, restore on every
   end path. Real input during a handover is confined to the handover window.
2. **Overlay:** Hand over / Let it finish buttons on the card, the handover badge with estimate text and Take
   back, the session-picker card for `linux-desktop-mcp handover`. Reuse WP1's prompt rendering and click path;
   canvas items stay hidden while any approval card is up (existing rule).
3. **CLI and docs:** `handover` / `takeback` subcommands; README section with a Hyprland bind example
   (`bind = SUPER, H, exec, linux-desktop-mcp handover` and `SUPER SHIFT, H` for `takeback`); PROTOCOL §4
   rows and the `screen.handover` event; CHANGELOG.

## Acceptance tests (unit, no live screen)

- Handover request validation (missing estimate, steps given, disallowed workspace, estimate > 1800).
- Grant via the approve socket starts the handover; real input from the owning session passes without a
  request, from another session it is refused.
- Estimate update replaces the remaining time; expiry + grace ends it with reason `estimate passed`; an update
  inside the grace keeps it.
- `done: true`, take-back CLI, pointer moved, panic stop, lock and session drop each end it and run restore
  (assert on the fake backend's focus/workspace calls).
- `--confirm-before` still refuses a gated click during a handover.
- A user-offered handover without an estimate within 20 s ends.
- The `handover` CLI alone never grants (only the overlay click does).
- Events: `offered`, `granted`, `estimate`, `ended` reach the owning session only.

## Live checks (maintainer present; these switch the visible workspace)

Use a test daemon and overlay with their own `--socket` and `LINUX_DESKTOP_MCP_STATE_DIR`, the apps in
`tests/apps/` on workspace 9. List them in the report for the maintainer to run: grant from the card, grant
from the hotkey card, estimate update shown on the badge, take back by hotkey, by mouse and by button, expiry
after a missed update, `done`, and that the user's window and workspace come back each time.

## Ground rules

As in `docs/PLAN-0.4.md`: `CARGO_BUILD_JOBS=2 nice -n 15`, one cargo command at a time, fmt + clippy
`-D warnings` + tests, CHANGELOG entry. No live checks that switch the visible workspace or move the real
pointer without the maintainer. Kill processes by PID only. Don't touch the user's running overlay
(`~/.cargo/bin/linux-desktop-mcp overlay`). Do not merge into main, tag, publish or push: leave the branch for
review and report what it does, test counts, and the live checks.

## Open questions for the maintainer

1. Grace after a missed estimate: 15 s, or different?
2. Should pointer movement end a handover (grabbing the mouse = "I'm back"), or only the hotkey and Take back
   button, so a nudge of the mouse doesn't stop a long task?
3. Should the agent's window be moved to the user's current workspace for the handover (so the user stays on
   their workspace), or should the screen switch to the agent's workspace (current lease behaviour)?
