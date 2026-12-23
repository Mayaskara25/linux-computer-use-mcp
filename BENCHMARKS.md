# Quantized Performance & Accuracy Ledger

Every phase records objective numbers via `./target/release/linux-desktop-mcp bench` and cold-start timings on the target machine (`Arch Linux`, `Hyprland 0.57.2`, `1920x1080`, `rustc 1.100.0`).

## Metrics Tracked

| Category | Metric | Why It Matters |
| :--- | :--- | :--- |
| **Cold-Start CLI** | `windows`, `doctor`, `screenshot` (p50 ms) | Measures process startup + IPC/D-Bus handshake overhead for scripted CLI usage |
| **Warm In-Process** | `desktop_bounds`, `list_windows`, `capture_screen`, `uinput_move_to` (p50 ms/µs) | Measures real MCP `serve` hot-path latency per tool call |
| **Functional Accuracy** | `cursor_accuracy` (mean & max px error via Hyprland `j/cursorpos`) | Quantizes `/dev/uinput` `ABS_X`/`ABS_Y` precision against compositor ground truth |
| **Footprint** | Release binary size (MB), `VmHWM` peak RSS (kB), OS `Threads` | Catches dependency bloat, frame double-allocations, and accidental extra runtimes |
| **A11y Efficiency *(Phase 3)*** | `a11y_walk` (ms), elements returned, snapshot bytes/tokens | Quantizes AT-SPI2 speed & LLM token cost |

---

## Phase 1 Baseline (Post-Review Wins) → Phase 2 (`/dev/uinput` + `wl-copy`)

### Cold-Start CLI (5-run median, release binary)
| Metric | Phase 1 (initial) | Phase 2 (+ Phase 1 review wins) | Delta |
| :--- | ---: | ---: | :--- |
| Binary size (stripped, thin LTO) | `2.9 MB` | `3.1 MB` *(+`evdev`)* | `+0.2 MB` |
| `windows` (cold median) | `3.88 ms` | **`3.59 ms`** | `-7.5%` |
| `doctor` (cold median) | `3.97 ms` | `4.50 ms` *(min `2.93 ms`)* | ~flat |
| `screenshot` 1080p (cold median) | `68.19 ms` | `78.82 ms` | ~noise (dominated by `grim` + PNM→RGBA) |

### Warm Hot-Path, Accuracy & Footprint (`linux-desktop-mcp bench --runs 5`)
| Metric | Min | Median (`p50`) | Max |
| :--- | ---: | ---: | ---: |
| `desktop_bounds` (Hyprland `.socket.sock`) | `0.19 ms` | **`0.31 ms`** | `1.12 ms` |
| `list_windows` (parallel `clients` + `activewindow`) | `0.28 ms` | **`0.31 ms`** | `0.35 ms` |
| `capture_screen` (`1920x1080`, `grim -t ppm`) | `67.79 ms` | **`71.41 ms`** | `90.48 ms` |
| `uinput_init` (one-time virtual pointer + keyboard) | — | **`121.58 ms`** | *(includes 120 ms udev settle)* |
| `uinput_move_to` (warm `/dev/uinput` write) | `10.60 µs` | **`14.47 µs`** | `17.18 µs` |
| `cursor_accuracy` (4 points vs Hyprland `cursorpos`) | — | **`0.00 px` mean** | **`0.00 px` max** |
| Process footprint | — | **`26,820 kB` peak RSS** | **`1` OS thread** |

---

## Phase 3 (Live AT-SPI2 Walker + In-Place 5×7 SoM Overlay + Direct `P6` PPM Decoder)

### Warm Hot-Path, Accuracy & Footprint (`linux-desktop-mcp bench --runs 5`, 1 warmup)
| Metric | Phase 2 p50 | Phase 3 p50 | Delta / Notes |
| :--- | ---: | ---: | :--- |
| Binary size (stripped, thin LTO) | `3.1 MB` | **`3.2 MB`** | `+0.1 MB` (full AT-SPI2 + SoM, zero `ab_glyph`/`atspi` bloat) |
| `desktop_bounds` (warm) | `0.31 ms` | **`0.08 ms`** | `-74%` (warmup + `from_slice`) |
| `list_windows` (warm) | `0.31 ms` | **`0.10 ms`** | `-68%` (warmup + `tokio::join!`) |
| `capture_screen` (1920×1080) | `71.41 ms` | **`58.78 ms`** | **`-17.7%`** (`min 49.86 ms`, direct `P6` PPM parser, dropped `pnm`) |
| `a11y_walk` (5 nodes, `zbus` concurrent) | — | **`1.07 ms`** | `min 0.72 ms` (re-benchmark on Firefox/GTK app for 100+ node load) |
| `som_annotate` (in-place 5×7 bitmap) | — | **`0.26 µs`** | Zero extra frame allocation, zero font-file I/O |
| `uinput_move_to` (warm) | `14.47 µs` | **`10.32 µs`** | **0.010 ms** per pointer move |
| `cursor_accuracy` (5 points vs Hyprland) | `0.00 px` | **`0.00 px`** | `mean=0.00 px`, `max=0.00 px` |
| Footprint (`VmHWM` / `Threads`) | `26.8 MB / 1` | `28.7 MB / 2` | `zbus` Tokio connection spawns 1 socket-reader task |

---

## Phase 4 (MCP Stdio Server — All 11 Tools + `--read-only` Guard)

### Live MCP JSON-RPC Stdio End-to-End RTT (`target/release/linux-desktop-mcp serve --read-only`, `3.4 MB`)
| MCP Call | Result (p50) | Notes |
| :--- | ---: | :--- |
| `initialize` | **`2.33 ms`** | Full process spawn + handshake |
| `tools/list` (11 tools) | **`0.37 ms`** | Compact JSON schemas |
| `tools/call` `desktop_list_windows` | **`0.33 ms`** | Persistent Hyprland `.socket.sock` IPC |
| `tools/call` `desktop_snapshot` (text-only) | **`0.63 ms`** | Persistent `A11yClient` + deterministic BFS |
| `tools/call` `desktop_snapshot` (`+PNG +SoM`) | **`134.62 ms`** | `b64 = 10,124.8 KB` *(caught by metrics: `NoFilter` + `Fast` PNG is too large; switch to JPEG/downscale!)* |
| `--read-only` safety guard | **PASS** | Blocked `desktop_press` with `isError: true`, zero stderr noise |

---

## Phase 5 (Phase 4 Fixes + Model-Selectable Resolution/JPEG + Socket Daemon + Multi-Compositor)

### Screenshot Payload & Resolution Control (`target/release/linux-desktop-mcp`, `4.5 MB`, `17/17` tests)
| Mode | p50 RTT | Min RTT | Base64 Payload | Delta vs Phase 4 PNG (`10,124.8 KB`) |
| :--- | ---: | ---: | ---: | :--- |
| **JPEG `max_width=1280` q80 (default)** | `136.07 ms` | `106.35 ms` | **`215.6 KB`** | **`-97.9%` (47× smaller!)** |
| **JPEG `max_width=800` q75 (fast)** | `125.97 ms` | `81.45 ms` | **`85.8 KB`** | **`-99.2%` (118× smaller!)** |
| **PNG `max_width=1280` Adaptive** | `105.76 ms` | `102.10 ms` | **`1,135.9 KB`** | **`-88.8%` (8.9× smaller)** |

### Warm UNIX-Socket Daemon CLI (`serve --socket` + `call`)
| CLI Command (end-to-end process spawn + UNIX socket RTT) | Min | Median (`p50`) |
| :--- | ---: | ---: |
| `linux-desktop-mcp call desktop_list_windows` | `2.66 ms` | **`3.48 ms`** |
| `linux-desktop-mcp call desktop_snapshot '{"include_screenshot":false}'` | `2.46 ms` | **`2.84 ms`** |

---

## Post-Audit Hardening & Optimization Pass (`113/113` tests, `clippy -D warnings` clean)

Key structural upgrades: end-to-end `RgbImage` + zero-copy in-place `P6` PPM decode, concurrent `a11y`+`capture`, fixed-point bilinear RGB downscaler (`resize_rgb_bilinear`), `Cache.GetItems()` AT-SPI2 fast path + sliding-window BFS, deduplicated `list_windows()`, TTL-cached `desktop_bounds()`, `inotify` 0 Hz idle overlay with **4 thin edge surfaces & 4-side simultaneous emerge/retract animation**, and `observe("diff")` baseline preservation after screenshots.

| Metric | Before (Pre-Audit HEAD) | After (Post-Audit) | Delta / Notes |
| :--- | ---: | ---: | :--- |
| Unit tests | `68` passing | **`113` passing** | `+45` tests (`0.17 s`), `0` clippy warnings |
| `capture_screen` (`1920x1080`, `RgbImage`) | `54.99–64.58 ms` | **`48.66 ms`** (`min 46.18 ms`) | In-place `P6` decode, `-4.7 MB` RSS |
| `list_windows` (warm) | `0.31–0.34 ms` | **`0.17 ms`** | **`-48%`** |
| `MCP desktop_snapshot +JPEG 1280px` | `136.07 ms` (Phase 5) / `202.97 ms` (`grim -s`) | **`96.26 ms`** (`min 89.56 ms`, `221.6 KB`) | **`-29%` vs Phase 5**, **`2.1×` faster than `grim -s`** |
| `MCP desktop_snapshot +JPEG 800px` | `125.97 ms` (Phase 5) | **`72.55 ms`** (`min 64.49 ms`, `98.8 KB`) | **`-42%` vs Phase 5** |
| `Diff after screenshot` (`observe("diff")`) | Broken (full dump) | **`PASS` (`1.64 ms`)** | Restores 5–10× token savings in vision+a11y loops |
| `cursor_accuracy` (5 points, Hyprland) | `0.00 px` | **`0.00 px`** | `mean=0.00 px`, `max=0.00 px` |
| `bench` peak RSS (`VmHWM`) | `31,348 kB` | **`26,664 kB`** | **`-4.7 MB` (`-15%`)** |
| **Live 4-Edge Overlay Footprint** | `16–133 MB` pinned SHM, `10 Hz` poll | **`6,396 kB` (`6.2 MB`) total RSS, `1` thread, `0 Hz` idle** | `inotify`-driven, 4-side simultaneous emerge/retract |

---

## Comparison with `computer-use-linux` (2026-12-22)

[agent-sh/computer-use-linux](https://github.com/agent-sh/computer-use-linux) 0.7.73 (official release binary) and
`linux-desktop-mcp` 0.5.0, on our own hidden-workspace tasks. An agent (Claude Haiku) works in a window on a workspace
that isn't on screen, while the user's window keeps the focus. Four apps (Firefox, GTK3, GTK4, Qt5), three tasks each
(fill in a form, open one of 200 orders, read an invoice behind a tab), three runs per cell.

| | `linux-desktop-mcp` 0.5.0 | `computer-use-linux` 0.7.73 |
| :--- | ---: | ---: |
| Tasks completed | 25 / 35 | 22 / 36 |
| Median time | 19.6 s | 27.1 s |
| Median time, completed runs | 15.6 s | 26.0 s |
| Mean input tokens per run | 236k | 485k |
| Mean cost per run | $0.0080 | $0.0168 |
| Runs in which the user's window lost focus | 1 | 3 |

One of our 36 runs is left out of the first row: the real screen locked while it ran, and our server refuses input then.
The other rows include it.

Completed runs, ours / theirs:

| | Form | Orders | Billing |
| :--- | :---: | :---: | :---: |
| Firefox | 2/3 · 2/3 | 2/3 · 0/3 | 3/3 · 3/3 |
| GTK3 | 3/3 · 3/3 | 3/3 · 3/3 | 3/3 · 2/3 |
| GTK4 | 0/3 · 0/3 | 3/3 · 3/3 | 2/2 · 0/3 |
| Qt5 | 0/3 · 0/3 | **1/3 · 3/3** | 3/3 · 3/3 |

What this does and doesn't show:

- The completion rates are too close to call with three runs per cell. The differences in time and tokens are clearer.
- `computer-use-linux` was better at the Qt5 list: our agent opened the order but couldn't find the text that appeared
  outside the visible part of the list.
- Neither completed the GTK4 and Qt5 forms. In our runs the GTK4 check box and the Qt5 dropdown didn't react to
  accessibility actions, and the request for the screen had nobody to approve it.
- The tasks are ours and only cover background work. The prompt forbids taking focus, and many of the unfinished
  `computer-use-linux` runs stopped for that reason. Its terminal and browser DevTools routes, other models and other
  desktops were not tested.

Setup: a private nested Hyprland 0.57.2 per run, each server with its own official skill, `/dev/uinput` hidden from both,
`COMPUTER_USE_LINUX_HYPRLAND_BACKGROUND=1`, and `--allow-workspace 9 --no-overlay` for ours. Two runs at a time on one
machine, in alternating order.

### After the fixes (2026-12-23)

The changes made because of these runs are in the changelog. The same 36 runs of our server with them (commit `00267a2`):

| | 0.5.0 | With the fixes |
| :--- | ---: | ---: |
| Tasks completed | 25 / 35 | 30 / 36 |
| Qt5 orders | 1 / 3 | 3 / 3 |
| Firefox form | 2 / 3 | 3 / 3 |
| Firefox orders | 2 / 3 | 3 / 3 |
| GTK4 form, Qt5 form | 0 / 6 | 0 / 6 |
| Mean input tokens per run | 236k | 243k |
| Median time | 19.6 s | 25.6 s |

- The fixes were made for the failures seen in these same tasks, so 30 / 36 is not a fair number to hold against
  `computer-use-linux`, which was not run again. Use the first table for that.
- The times of the two days can't be compared: the machine was in use during the second round.
- The two forms still need real input. Sending keys to the hidden window reaches both apps, but they don't report which
  control has the focus there, so it would mean typing blind. On the virtual screen, real input is available.
