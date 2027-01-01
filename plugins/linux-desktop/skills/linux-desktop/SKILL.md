---
name: linux-desktop
description: How to operate Linux desktop apps quickly and reliably with the linux-desktop-mcp tools (desktop_snapshot, desktop_press, desktop_type, desktop_batch, ...). Read this before the first desktop_* call of any task that clicks, types, reads or fills in something in an app or browser window on the user's Linux desktop.
---

# Operating a Linux desktop with linux-desktop-mcp

Your own turns are the slow part: a tool call takes well under a second, a turn takes several. Finish in as few
turns as you can, and check results with `expect` rather than with extra looks.

## First: do you need the screen?

If you have a shell or an API and the user didn't ask for the app itself to be used, use that. Editing a file,
converting an image or reading a page is faster and safer without a GUI.

## Choose a channel

Check the tools exposed by this session. Use accessible controls first. Prefer an enabled
`desktop_tab` for a Chromium page without editable controls and `desktop_terminal` for a
supported shell. Both require explicit server configuration. Never bypass a refusal by
sending equivalent keystrokes. For canvas or missing controls use a visible screenshot.
Consult [desktop details](references/desktop.md) for Ferron, GTK, pointer actions and overlays,
or [background work](references/background.md) for simultaneous jobs and interrupted commands.

## The short path

1. If the desktop tools must be loaded first, load these together in one go: `desktop_list_windows`,
   `desktop_snapshot`, `desktop_batch`, `desktop_press`, `desktop_type`, `desktop_get_text`, `desktop_wait_for`,
   `desktop_status`.
2. Take one snapshot of the window: `desktop_snapshot {"window_id": "<part of the title or class>"}`. Skip
   `desktop_list_windows` if you already know the title, but check that the window that comes back is the right
   app. If two windows could match, list them and use the `id`. Later name targets search this same window.
3. Plan every step you can already see, and send them as **one `desktop_batch`** (up to 100 steps).
4. Read the observation that comes back with the batch. It shows what changed, so don't take another snapshot.
5. Check `desktop_review` for multi-window work and verify the result in the app. Then `desktop_status {"done": true, "note": "<result>"}`, then answer.

A whole form in one call:

```json
{"actions": [
  {"tool": "desktop_type", "args": {"target": {"name": "Full name", "role": "in"}, "text": "Ada Lovelace", "replace": true}},
  {"tool": "desktop_type", "args": {"target": {"name": "Country", "role": "cmb"}, "text": "Norway"}},
  {"tool": "desktop_press", "args": {"target": {"name": "Send me news", "role": "chk"}}},
  {"tool": "desktop_press", "args": {"target": {"name": "Save", "role": "btn"}},
   "expect": {"target": {"name": "Saved"}, "timeout_ms": 5000}}
]}
```

Inside a batch, use the plain tool names shown here, without any `mcp__...__` prefix. `expect` works only on batch
steps; after a single action, read its observation or use `desktop_wait_for`.

A batch stops at the first step that fails and reports which steps were done. Fix that step and send the rest;
don't repeat the finished ones.

Send a single action instead when you can't predict what it will show, or when it can't be undone (send, pay,
delete, publish). Do those only if the user asked for them.

**Several fields of one window:** `desktop_fill {"window_id": "Signup", "fields": [{"name": "Full name", "value": "Ada"},
{"name": "I agree", "value": true}], "submit": "Save"}` does it in one call and reads each back; on an error, repeat only
the fields it does not list as right. A hidden Firefox often can't confirm: check the page before writing again.

**Browser page (only when `desktop_tab` is listed):** `desktop_tab {"window_id": "Signup"}` reads the page; add
`target` with `text` or `press`, or `key`, to act. Respect access refusals. Confirm the window and tab before acting.

## Targets

- Use names: `{"name": "Save", "role": "btn"}`. Names are matched as case-insensitive substrings; add
  `"exact": true` if several match.
- The same button on many rows: `{"name": "Open", "near": "Order 4821"}` picks the one on that row.
- **Fields without a name:** if the snapshot shows the label and the field as two items (`txt "Full name"`, then a
  bare `in` or `cmb`), the name belongs to the label. Leave `name` out and target the field beside it:
  `{"role": "in", "near": "Full name"}`. "Does not implement EditableText" usually means you hit the label.
- Rows and page parts that are scrolled out of view can be reached by name. Don't scroll to look for them.
- Use element IDs (`e12`) only from the latest observation. Never guess one.
- **Dropdowns:** the options of a closed dropdown are not listed. `desktop_type` the option's text into the dropdown.
  If the answer is that it "exposes no options" (Firefox 162 and later on a hidden workspace), it needs real
  input: do every other step first, then ask for the screen.
- **Check boxes** toggle. Press once, then read the state (`✓`) before pressing again.
- Leave out `action` and `pointer`. The server picks the right action and tries background input first; guessing
  action names only produces errors.

## Reading

- The snapshot is text and cheap. For a long or cut-off value use `desktop_get_text` with a target; on a list
  row it returns the contents of the row.
- To find something in a big window, add `"query": "order 118 open"` to `desktop_snapshot` instead of raising
  `max_tokens`: it searches the last snapshot and lists only the matches; `"fresh": true` reads the window again.
- To move or resize a window (an app too narrow for its buttons, two windows side by side): `desktop_window`; where supported (unavailable on Ferron).
- Terminals: if `desktop_terminal` is listed, use it (no focus needed; `text`+`submit`, `keys:["ctrl+c"]`) and read its reply
  before the next command. It never types at a password prompt or into your own terminal: ask the user.
- Work in several apps: one `desktop_batch` with `lanes` (`[{"window_id": ..., "actions": [...]}, ...]`, background only) runs
  them at the same time. Use 2–6 distinct windows, 100 steps total.
- After opening details in a long list, the new text may be out of view: look for the `(changed outside the visible
  area: ...)` line, or filter for a word you expect.
- Leave `interactive_only` out when the answer is a text: it lists only controls.
- `desktop_ocr` and screenshots only see windows on a visible workspace. On a hidden one, use the text tools.

## Waiting

Wait for the thing itself: `desktop_wait_for`, or `expect` on the step that causes it. Use `desktop_wait` only
if there is nothing to look for. Windows can be waited for with `appears`, `disappears` or `focused`.

## When an app shows no elements (canvas, games, terminals, some Java apps)

The snapshot then reads the picture by itself: `ocr` items are text, `ico` items are icons, both marked on the attached
screenshot. Press them by name or ID like any element. For the rest:

1. Click what isn't labelled with `x`, `y` and `coord_space: "screenshot"`; `desktop_zoom` shows small detail.
2. Prefer keyboard shortcuts and typed values to dragging and menus; they need no aiming.
3. Batch the steps you are sure of (open dialog, type value, Enter) and look once at the end.

Chromium and Electron apps expose their pages only when started with `--force-renderer-accessibility`. If the
page is empty, tell the user or carry on by screenshot.

## If you have `desktop_launch`: a screen of your own

Then this server works on a hidden screen, not on the user's desktop. Their open windows aren't there.

- Open what you need: `desktop_launch {"argv": ["gimp", "/home/me/photo.png"]}`. The first snapshot comes back with it.
- Real input and screenshots always work, so never ask for the screen. Windows are stacked; `desktop_focus` switches.
- Browser: use a separate profile, `["firefox", "--no-remote", "--profile", "<folder>", "<url>"]`. The user's own is locked while
  their browser runs, and logins aren't in the new one.
- Programs use the user's real files. An editor may reopen their unsaved draft: open a new document, don't type into it.
- Save your work: everything closes when the session ends.

## When background input doesn't take

Windows on a workspace the user isn't looking at can only get background input. If a step is refused or has no
effect, don't try variations of it. Ask for the screen once:

- one or two clicks: `desktop_request_screen` with `window_id`, `reason` and `steps`
- anything longer: `mode: "handover"` with `window_id`, `reason` and `estimate_s`. One handover for the whole
  job, not one request per click.

It returns `pending`: do other work, or poll with `request_id` and `wait_ms: 30000`. If the user says no,
or nobody answers after two polls, stop and tell them what is left. If the window is already on the visible workspace, act directly without asking.

## Common situations

- **File dialogs:** type the full path into the name field and press the dialog's button, instead of clicking
  through folders. If a file is missing or can't be opened, read the dialog's message.
- **Web fields:** if real input is used, put `expect: {"target": ..., "state": "focused"}` on the click before
  typing. Banners and pop-ups can take the click.
- **"Keyboard focus moved" or `user_moved`:** the user is using the computer. Call `desktop_focus` on your
  window once; if it happens again, wait or ask.
- **A dialog you didn't expect:** read it before pressing anything. It may be the reason the last step did nothing.

## Two failures, then change method

If the same step fails twice, don't try it a third time. Read the error (it usually names the fix), take one fresh
snapshot, then move to the next method: name target, keyboard shortcut, screenshot with coordinates, asking for
the screen, telling the user. Never report success you haven't seen in an observation.
