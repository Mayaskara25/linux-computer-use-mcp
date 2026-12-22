# Plan 0.5.0: virtual screen and automatic vision labels

Two features in one release: the agent can work on a screen of its own (ROADMAP 0.5), and an app that exposes
nothing readable is labelled from its pixels (the core of ROADMAP 0.7). They belong together: pixels of a window
on a hidden workspace can't be captured, but a virtual screen can always be captured.

## A. Virtual screen

`serve --virtual-screen[=WIDTHxHEIGHT]` (default 1280x800).

| Part | Decision | Why |
|---|---|---|
| Compositor | headless `sway`, a child of the server | wlroots protocols, IPC and backend exist; ~0.2 s start, ~120 MB |
| Session | private `XDG_RUNTIME_DIR` and D-Bus session bus per server | own accessibility bus, no clash with the user's at-spi socket; single-instance apps open here, not on the user's desktop |
| Input | `zwlr_virtual_pointer_v1` + `zwp_virtual_keyboard_v1` with an uploaded US keymap | never `/dev/uinput`; the user's pointer, focus and clipboard are untouched |
| Environment | `screen::ScreenEnv`, given only to the calls that belong to the screen | overlay, notifications, lock check and panic stop stay on the host |
| Lifetime | ends with the server, even when it is killed (`setpriv --pdeathsig`) | nothing runs on unattended |
| Apps | `desktop_launch {argv}`, listed only with a virtual screen | argv, never a shell string |
| Watching | badge on the host; `linux-desktop-mcp screen view` opens a view-only window | no network, no VNC |

Safety: panic stop, host lock and `--read-only` apply unchanged. It is **not a sandbox**: programs run as the user,
with the user's files. `overlay_*` items tied to a position are refused (they draw on the user's screen);
`desktop_request_screen` isn't needed and says so.

Not in this release: Tier B (a headless output for windows already open on Hyprland), `desktop_launch` on the host.

## B. Vision labels

When a snapshot finds no usable tree and the window's pixels can be captured, the server reads the text (tesseract, if
installed), finds icon-sized shapes, and adds both to the element list and to the screenshot as numbered marks:
`e4 ocr Export`, `e9 ico`. They are ordinary elements: `desktop_press` takes the ID or the name, with real input.
Without tesseract the icons are still marked.

- Usable means more than two elements that an agent could act on or read, not counting title-bar buttons.
- Marks are cached by frame, so an unchanged window isn't read twice.
- `--vision-only` keeps its meaning (coordinates only).

## Checks

1. Unit tests: environment, input translation, usable-tree rule, shape finder, role matching, launch arguments.
2. Live, on the virtual screen: GTK3, GTK4, Qt, Firefox (dropdown that fails on a hidden workspace), an X11 app,
   GIMP and a canvas app without a tree; the host's focus, pointer and clipboard stay as they were.
3. Clean-up after a normal exit and after `kill -9`; two screens at once.
4. The benchmark tasks with Haiku, hidden workspace against virtual screen.
