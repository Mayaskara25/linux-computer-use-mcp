# Two-Package Linux Computer-Use Stack Plan: `linux-desktop-mcp` + `saathi`

A focused, execution-ready plan for shipping a fast, Skydive/Freefall-style Linux desktop companion on Wayland (Hyprland first, portable across compositors) using **two clean Rust packages** joined over local Unix domain sockets — while leaving a stable socket seam so `voice` (or any STT frontend) can plug in later once its UI and accuracy are ready.

---

## 1. Architecture & Package Boundaries

| Package | Role | Owns | Never Does |
|---|---|---|---|
| **`linux-desktop-mcp`** (this repo) | **Eyes + Hands + Canvas** | AT-SPI2 trees & stable `eNN` IDs, compositor backends (Hyprland/Sway/portal/X11), `/dev/uinput` + Wayland virtual pointer/keyboard, isolated `--virtual-screen`, screenshots + Set-of-Mark + OCR + zoom, border & on-screen companion canvas (`overlay_*`), panic `STOP`, session-lock & workspace guards, warm multi-client Unix socket & stdio MCP | Network calls (except the opt-in DevTools port on `127.0.0.1`), TLS, API keys, LLM prompts or agent loops |
| **`saathi`** (sibling repo: `../saathi`) | **Brain + Companion** | Streaming action loop, line command grammar, LLM providers & fd-isolated key handling, modes (`dry-run`, `guide`, `background`, `drive`), local SVG (`resvg`) vs. image-API routing, risk gate & confirmations, live steering (`task.steer`), task daemon (`saathi.sock`), delegation MCP server (`saathi mcp`), JSONL run logs & `replay` | Touching AT-SPI2, `/dev/uinput`, Wayland layer-shell, or `hyprctl` directly — all screen I/O goes through `linux-desktop-mcp.sock` |

```mermaid
flowchart LR
    CC["Claude Code / Codex / Antigravity"] -- "MCP stdio (fine control)" --> LDM_STDIO["linux-desktop-mcp serve"]
    CC -- "MCP stdio (delegation: task_run / task_start)" --> SAATHI_MCP["saathi mcp"]
    CLI["CLI / Hyprland fuzzel-rofi hotkey"] -- "JSONL Unix socket" --> SAATHI_D["saathi serve (saathi.sock)"]
    PTT["saathi listen (push-to-talk)"] -- "audio, warm HTTP/2" --> STT["STT API (Whisper-class)"]
    PTT -- "transcript as task / steer" --> SAATHI_D
    VOICE["Later: voice project / any STT client"] -. "JSONL Unix socket" .-> SAATHI_D
    SAATHI_MCP -- "JSONL Unix socket" --> SAATHI_D
    SAATHI_D -- "JSON-RPC 2.0 Unix socket" --> LDM_D["linux-desktop-mcp serve --socket"]
    SAATHI_D -- "warm HTTP/2 SSE (in-process)" --> LLM["OpenRouter / Anthropic / Ollama / llama.cpp"]
    LDM_D --> SCREEN["AT-SPI2 + Compositor + uinput / Virtual Screen + Companion Overlay"]
```

> [!IMPORTANT]
> **Single safety choke point:** Panic stop (`linux-desktop-mcp stop`), session-lock detection, `--read-only`, `--allow-workspace`, and `--virtual-screen` isolation remain enforced inside `linux-desktop-mcp`. Every caller — direct MCP, `saathi`, CLI `call`, and future `voice` — inherits those guarantees unconditionally. `saathi` layers semantic risk confirmations and human cursor-takeover checks on top.

### Four Entry Points (All Four Planned)
1. **Fine-grained MCP (works today):** Coding agents call `desktop_snapshot`, `desktop_press`, `desktop_batch`, etc. directly.
2. **Sub-agent MCP delegation (`saathi mcp`):** Coding agents hand off GUI chores (`task_run("export the diagram in Draw.io to /tmp/out.png")`) so a fast, cheap model executes the 6–12 GUI turns without polluting the coding agent's context window with screenshots.
3. **CLI & Hyprland Hotkey Launcher:** `saathi --drive "sort Downloads by date"`, or a Hyprland keybind piping `fuzzel --dmenu` / `rofi -dmenu` into `saathi` with live on-screen bubble responses.
4. **Voice (push-to-talk, saathi Milestone 3b):** `saathi listen` on a hotkey records while held, sends the audio to a cheap speech-to-text API (any OpenAI-compatible `/audio/transcriptions` endpoint), and runs the transcript as `task.start` or `task.steer`. The standalone `voice` project stays parked; because `saathi.sock` speaks a clean JSONL task protocol (see `../saathi/docs/SOCKET_PROTOCOL.md`), it or any local `whisper.cpp` script can replace the API later without changing `saathi`.

---

## 2. Phase 0 — Shared Socket Contract & Multi-Client `linux-desktop-mcp`

Currently `src/mcp/mod.rs` stores `elements`, `ids` (`IdRegistry`), `prev_view`, `last_shot`, `last_frame_hash`, and `window_key` directly on a single `McpServer`, and `run_unix_socket` handles one client at a time with a 30-second idle read timeout (`SOCKET_READ_TIMEOUT`). Before `saathi` depends on the daemon, the socket becomes a concurrent, versioned local API (specified in [`docs/PROTOCOL.md`](./PROTOCOL.md)).

### 2.1 Split `McpServer` into `SharedDaemon` + `ClientSession`
- **`SharedDaemon` (`Arc<SharedDaemon>`):**
  - `backend: Box<dyn CompositorBackend>`
  - `a11y: tokio::sync::Mutex<Option<A11yClient>>` (or cloned `zbus::Connection` inside `A11yClient` for concurrent read-only walks)
  - `input_lock: tokio::sync::Mutex<InputDriverState>` wrapping `Option<UinputDriver>` (or `WlrootsVirtualInput`), `last_pointer_pos: Option<(i32, i32)>`, and clipboard paste/restore sequencing — guarantees two clients never interleave pointer glides, keystrokes, or clipboard restores
  - `bounds_cache: tokio::sync::Mutex<Option<(Rect, Instant)>>`
  - `activity: ActivityTracker`, `lock_guard: SessionLockGuard`, `read_only: bool`, `allowed_workspaces: Vec<String>`
- **`ClientSession` (one per accepted Unix socket connection, or one for `run_stdio`):**
  - `session_id: u64` and `client_name: String` (from `initialize` `params.clientInfo.name`, defaulting to `"socket-client"` / `"stdio"`)
  - `elements: ElementMap`, `ids: IdRegistry`, `window_key: Option<String>`, `prev_view: Option<PrevView>`, `last_window_arg: Option<String>`
  - `last_shot: Option<ShotTransform>`, `last_frame_hash: Option<(String, u64)>`, `recent_paste_settled: bool`
  - **Why:** Client B taking a screenshot or snapshot can never overwrite Client A's `eNN` element registry, diff baseline (`prev_view`), or screenshot coordinate transform (`last_shot`).

### 2.2 Connection Lifecycle & Concurrency Rules
- `UnixListener::accept()` checks `SO_PEERCRED` (`cred.uid() == current_uid()`) on the `0600` socket, then spawns a `tokio::spawn` task owning a fresh `ClientSession`.
- **No idle disconnect between requests:** Remove the 30s idle disconnect when waiting for a new JSON-RPC line so `saathi serve` can keep a warm persistent connection indefinitely. Keep a strict timeout *once partial bytes of a line arrive* alongside `MAX_JSON_RPC_LINE_BYTES` (16 MiB) and a connection cap (32 concurrent local sessions).
- **Parallel reads, serialized mutations:** Read-only tools (`desktop_list_windows`, `desktop_snapshot`, `desktop_get_text`, `desktop_ocr`, `desktop_zoom`, `desktop_cursor`) run concurrently across sessions; mutating tools acquire `input_lock`.

### 2.3 Version Handshake, Client Identity & Executable Spec
- **`initialize`** adds `"desktopProtocol": 1` and `"capabilities": { "tools": {}, "desktop": { ... } }` (see [`docs/PROTOCOL.md`](./PROTOCOL.md)). `saathi` verifies `desktopProtocol == 1` on startup.
- **`StateFile` in `src/activity.rs`** adds `#[serde(default)] pub client: String` so `linux-desktop-mcp status` and `--waybar` show **`saathi controlling (thunar)`** vs **`claude-code observing (firefox)`**.
- **`tests/protocol_doc.rs`** parses tagged JSON request/response examples from `docs/PROTOCOL.md` and executes them in `cargo test` so the spec cannot drift from the implementation.

---

## 3. Phase 1 — `linux-desktop-mcp` Primitives Needed by `saathi`

`linux-desktop-mcp` makes no network connections, with one exception that is off by default: `desktop_tab` talks to a DevTools port on `127.0.0.1` that the user opened and named (`--devtools-port`). All additions below benefit standalone MCP agents too.

### 3.1 Smart AT-SPI Action Selection (`desktop_press`)
- Replace unconditional `DoAction(0)` with `A11yClient::do_named_or_press_action`: query `org.a11y.atspi.Action.GetActions` (fallback `NActions` + `GetName(i)`), match explicit `action` if provided, else prefer `"click"`, `"press"`, `"activate"`, `"jump"`, `"open"`, `"toggle"` (case-insensitive), falling back to pointer click only when `pointer: true`.

### 3.2 Background-Mode (`pointer: false`) Primitives
Optional `"pointer": true | false` (default `true`) on `desktop_press`, `desktop_type`, and `desktop_focus`:
- **`desktop_press(..., pointer: false)`:** AT-SPI `Action.DoAction` (or `Selection.SelectChild`); refuses cleanly if unavailable without touching `/dev/uinput`.
- **`desktop_focus(..., pointer: false)`:** `org.a11y.atspi.Component.GrabFocus` when targeting an element.
- **`desktop_type(..., pointer: false)`:** `org.a11y.atspi.EditableText` (`SetTextContents` / `InsertText`) directly over D-Bus — zero cursor movement, zero clipboard clobber.

### 3.3 Compositor-Abstracted Cursor & Human-Takeover Query (`desktop_cursor`)
- Add `async fn cursor_pos(&self) -> Result<Option<(i32, i32)>>` to `CompositorBackend` (Hyprland `j/cursorpos`, X11 `xdotool getmouselocation --shell`, `None` elsewhere).
- Track `last_pointer_pos` on the input driver and expose read-only `desktop_cursor` (`{ supported, x, y, last_agent_x, last_agent_y, user_moved }`) so `saathi`'s takeover gate never shells out to `hyprctl`.

### 3.4 On-Screen Companion Canvas (`overlay_bubble`, `overlay_text`, `overlay_image`, `overlay_draw`, `overlay_clear`)
Upgrades `src/overlay.rs` from 4 thin edge strips into the desktop's visual communication canvas alongside the safety border:
- **`overlay.sock` IPC:** Keep `inotify` on `state-<pid>.json` / `STOP` for the safety border, and add `$XDG_RUNTIME_DIR/linux-desktop-mcp/overlay.sock` (`0600`, `SO_PEERCRED`) for 20–60 Hz live token streaming (`< 1 ms` per frame, zero disk churn).
- **Five tools:**
  1. `overlay_bubble` — translucent companion chat/status card (docked or anchored near `element_id` / `(x, y)`), supporting incremental streaming updates plus clickable `[Stop]` and `ask` choice pills.
  2. `overlay_text` — wrapped multi-line Unicode + basic markdown (**bold**, `code`, bullets) placed at any `(x, y)` or relative to `element_id` (`above|below|left|right`), with `ttl_ms` or `pinned: true`.
  3. `overlay_image` — decodes local PNG/JPEG files and blits them into a rounded card at `(x, y)` (or corner PiP) with optional caption.
  4. `overlay_draw` — spatial ink (`point`, `box`, `circle`, `arrow`).
  5. `overlay_clear` — clears one `id` or all canvas surfaces.
- **Pure-Rust Wayland rendering:** `smithay-client-toolkit` (`wlr-layer-shell` `Layer::Overlay`) + **`cosmic-text`** + **`tiny-skia`**, HiDPI output scaling, empty `wl_region` click-through mask by default (selective button rect mask only for `[Stop]` / `[×]` / `ask` choices), mandatory TTL on unpinned items, and graceful `{ "supported": false }` fallback where `wlr-layer-shell` is unavailable.

### 3.5 Isolated Virtual Screen & Headless Workspace Execution
Lets the user keep working on their main desktop undisturbed while `saathi` operates apps in parallel:
1. **Tier A — Isolated Virtual Screen (`linux-desktop-mcp screen start|stop|view|launch` + `serve --virtual-screen`):**
   - Spawns an unprivileged headless wlroots compositor (`sway` or `Hyprland` with `WLR_BACKENDS=headless`, `WAYLAND_DISPLAY=wayland-saathi`).
   - Drives input via `WlrootsVirtualInput` (`zwlr_virtual_pointer_v1` + `zwp_virtual_keyboard_v1`, parameterized by optional `--seat <wl_seat>`) and runs `grim` + `wl-copy` against `wayland-saathi` — zero `/dev/uinput` collision, 100% isolated mouse, keyboard focus, and clipboard.
   - Optional corner **Picture-in-Picture preview** via `overlay_image` and interactive handoff window via `linux-desktop-mcp screen view` (`wayvnc` / viewer).
2. **Tier B — Same-Session Headless Output + `background` Mode:**
   - For windows *already open* on the main Hyprland session: bind Workspace 9 to `hyprctl output create headless SAATHI-1` (keeps Workspace 9 rendered for `grim -o SAATHI-1`) and drive GTK/Qt apps via `pointer: false` AT-SPI actions.
3. **Tier C (Post-Launch) — Secondary `wl_seat` in Main Session (`--seat seat-saathi`):**
   - Core Wayland (`wayland.xml`), toolkits, and `zwlr_virtual_pointer_v1` / `zwp_virtual_keyboard_v1` already support multiple independent `wl_seat`s in one session (works natively on Sway today). Post-launch, a focused Hyprland `hyprpm` C++ plugin (and upstream Hyprland PR) exposing a virtual secondary `wl_seat` on `SAATHI-1` unlocks same-session movable windows (`Super+Shift+9`) with full pointer/focus/clipboard isolation.

### 3.6 `setup`, Systemd User Unit & `doctor` Hints
- `linux-desktop-mcp setup`: writes/enables `~/.config/systemd/user/linux-desktop-mcp.service` (`serve --socket`) and checks `/dev/uinput` udev rules.
- `linux-desktop-mcp doctor`: reports `linux-desktop-mcp.sock`, optional headless virtual-screen tools, and optional `saathi` availability.

---

## 4. Phase 2 — `saathi` Summary (Full Detail in `../saathi/PLAN.md`)

- **Warm in-process streaming client:** `hyper` + `rustls` HTTP/2 connections kept alive and pre-warmed on task start / push-to-talk; keys only in memory (never in `argv`, a child process or on disk); prompt caching from v0.1. Latency targets and techniques: `../saathi/PLAN.md` §5b. Providers: `openai_compat` (OpenRouter, Ollama, `llama-server`, vLLM, Groq, DeepSeek) and `anthropic` (with `cache_control`).
- **Streaming line grammar:** Acts line-by-line as `\n` arrives; aborts stream immediately on error, confirmation gate, modal/window shift, or live user `task.steer` redirection.
- **Model-chosen visuals:** `show_svg` (`resvg` `< 5 ms`, `$0` diagrams/charts), `crop_pin` / `show_image` (`< 10 ms`, `$0` screen excerpts/files), and `gen_image` (paid API `image_model` for rich illustrations).
- **Skydive-class continuity & safety:** Warm conversational sessions (`session_ttl_sec`), global & per-app custom instructions (`~/.config/saathi/apps/<class>.md`), speed tiers (`--fast` / `--smart`), deterministic Rust confirmation gate (`notify-send` + on-screen `overlay_bubble` pills, deny-on-timeout), password-field hard block, and `desktop_cursor` takeover yield.

---

## 5. Distribution Without AUR Registration

1. **Self-hosted Arch `pacman` repository on GitHub Pages:** GitHub Actions builds `.pkg.tar.zst` from in-repo `PKGBUILD`s (`archlinux:latest`), runs `repo-add`, and deploys to GitHub Pages (`pacman -Syu linux-desktop-mcp saathi`). Keep `packaging/aur/PKGBUILD` in both repos for `makepkg -si`.
2. **`crates.io` + `cargo-binstall` prebuilt binaries:** GitHub Releases publish `x86_64` / `aarch64` tarballs + `SHA256SUMS` wired to `[package.metadata.binstall]`, paired with `linux-desktop-mcp setup` & `saathi setup`.
3. **Verified `install.sh` + optional `flake.nix`.**

---

## 6. Ordered Milestones & Verification Gates

1. **Milestone 1 (`linux-desktop-mcp` Protocol v1 & Primitives):** `SharedDaemon` + `ClientSession` concurrency, `desktopProtocol: 1`, client identity in `status`/Waybar, smart `desktop_press`, `pointer: false` background tools, `desktop_cursor`, `setup`, `docs/PROTOCOL.md` + `tests/protocol_doc.rs`.
2. **Milestone 2 (`saathi` v0.1 Core Loop, Steering & MCP Delegation):** `/workspace/Projects/saathi` scaffold, `desktop.rs`, `grammar.rs`, `observe.rs`, `anthropic` (default, Claude Haiku 5.5, prompt caching on) + `openai_compat` providers over the warm HTTP/2 client, `gate.rs`, `loop_runner.rs` + `task.steer` + warm sessions + custom instructions, `saathi.sock` daemon, CLI, `saathi mcp`, `saathi replay` with latency marks. *(Gate: 5 `docs/TESTING.md` tasks pass end-to-end.)*
3. **Milestone 3 (On-Screen Companion Canvas, SVG/Image Display, `guide` & `background`):** `overlay.sock` + `cosmic-text` + `tiny-skia` (`overlay_bubble`, `overlay_text`, `overlay_image`, `overlay_draw`, `overlay_clear`), `saathi` live speech streaming + `show_svg` (`resvg`) / `gen_image` / `crop_pin`, `guide` & `background` verification; in `linux-desktop-mcp` 0.4 also `settle: "auto"` and the events framework (`overlay` + `window` topics). Then saathi Milestone 3b: push-to-talk voice with local instant commands.
4. **Milestone 4 (Isolated Virtual Screen & Headless Output):** `linux-desktop-mcp screen` + `serve --virtual-screen`, `WlrootsVirtualInput` (`--seat`-ready), corner PiP preview, `screen view`, and Hyprland `SAATHI-1` headless output workflow.
5. **Milestone 5 (Vision Polish, Streaming STT & Benchmarks):** Tier-2 canvas tasks, streaming speech-to-text with planning on partial transcripts, and head-to-head `BENCHMARKS.md` (direct frontier MCP vs. `saathi` on Claude Haiku 5.5 and local), including time-to-first-action and per-step latency.
6. **Milestone 6 (Packaging, Pacman Repo & Launch):** Release CI (`crates.io`, `cargo-binstall`, GitHub Pages `pacman` repo, `install.sh`), Hyprland 30s demo GIF, cross-linked READMEs.
7. **Milestone 7 (Optional Live Mode, post-launch):** `saathi --live` with a realtime voice model fed ~1 frame/s, using the same daemon guards and gate; kept only if it beats the turn-based loop on latency at an acceptable cost.
