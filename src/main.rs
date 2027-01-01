use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use linux_desktop_mcp::a11y::{A11yClient, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ELEMENTS};
use linux_desktop_mcp::activity;
use linux_desktop_mcp::backends::detect_backend;
use linux_desktop_mcp::backends::hyprland::HyprlandBackend;
use linux_desktop_mcp::doctor::run_doctor;
use linux_desktop_mcp::input::MouseButton;
use linux_desktop_mcp::input::clipboard;
use linux_desktop_mcp::input::uinput::{UinputDriver, is_direct_typeable};
use linux_desktop_mcp::mcp::terminal::Terminals;
use linux_desktop_mcp::mcp::{McpServer, call_unix_socket, default_socket_path};
use linux_desktop_mcp::screen;
use linux_desktop_mcp::session_lock;
use linux_desktop_mcp::types::Rect;
use linux_desktop_mcp::vision::som;

/// Write one line to stdout; a closed pipe (`... | head -1`) exits 0 quietly instead of panicking.
fn out_line(line: &str) {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        if err.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error: failed writing to stdout: {err}");
        std::process::exit(1);
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "linux-desktop-mcp",
    version,
    about = "Native Computer-Use MCP server for Linux & Wayland (AT-SPI2 + /dev/uinput)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start stdio for plugins, or bridge when LINUX_DESKTOP_MCP_SHARED=1
    Plugin,
    /// Relay MCP stdio to a running same-user daemon, one connection per client
    Bridge {
        /// Override the default daemon socket
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Check /dev/uinput, AT-SPI2 D-Bus, compositor IPC, and helper tools
    Doctor,

    /// Install and enable the systemd user unit that runs `serve --socket`
    Setup {
        /// Only print the unit file; write nothing and do not touch systemd
        #[arg(long)]
        print: bool,

        /// Write the unit file but do not run `systemctl --user daemon-reload` / `enable --now`
        #[arg(long)]
        no_enable: bool,

        /// Run the installed daemon with `--read-only` (observe only, no input)
        #[arg(long)]
        read_only: bool,

        /// Run the installed daemon with `--allow-workspace <NAME>` (repeatable); recommended
        #[arg(long = "allow-workspace", value_name = "NAME")]
        allow_workspace: Vec<String>,
    },

    /// List open windows from the active compositor backend
    Windows {
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Focus a window by its backend ID (e.g. 0x55563eb219f0 on Hyprland)
    Focus {
        /// Window identifier from `windows`
        window_id: String,
    },

    /// Capture a screenshot via the active compositor backend
    Screenshot {
        /// Optional output PNG file path (if omitted, verifies capture and prints dimensions)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Optional capture region formatted as `x,y,width,height`
        #[arg(short, long)]
        region: Option<String>,
    },

    /// Move virtual cursor to (x, y) and click via /dev/uinput
    TestClick {
        x: i32,
        y: i32,
        #[arg(short, long, default_value = "left")]
        button: MouseButton,
    },

    /// Type text via /dev/uinput (or wl-copy + Ctrl+V for Unicode / --clipboard)
    TestType {
        text: String,
        #[arg(long)]
        clipboard: bool,
        #[arg(long, default_value_t = 4)]
        delay_ms: u64,
    },

    /// Press a hotkey chord via /dev/uinput (e.g. `test-hotkey ctrl shift p`)
    TestHotkey {
        #[arg(required = true)]
        keys: Vec<String>,
    },

    /// Inspect the live AT-SPI2 accessibility tree of the active (or target) window
    /// and optionally save a Set-of-Mark annotated PNG
    Inspect {
        /// Optional window ID or class substring (defaults to currently focused window;
        /// pass `all` to inspect all registered AT-SPI2 apps)
        #[arg(short, long)]
        window: Option<String>,

        /// Optional output PNG path to save a Set-of-Mark annotated screenshot
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Maximum interactive elements to return
        #[arg(long, default_value_t = DEFAULT_MAX_ELEMENTS)]
        max_elements: usize,

        /// Maximum AT-SPI2 traversal depth
        #[arg(long, default_value_t = DEFAULT_MAX_DEPTH)]
        max_depth: usize,

        /// Output JSON instead of compact Playwright-style text
        #[arg(long)]
        json: bool,
    },

    /// Run quantized warm-latency, footprint, AT-SPI2, SoM, and cursor-accuracy benchmarks
    Bench {
        /// Number of warm iterations per primitive
        #[arg(short, long, default_value_t = 5)]
        runs: usize,

        /// Skip non-destructive /dev/uinput pointer accuracy test
        #[arg(long)]
        skip_pointer: bool,
    },

    /// Start the MCP server over stdio (or a local UNIX socket daemon with --socket)
    Serve {
        /// Disable all mutating input/focus tools (safe inspection mode)
        #[arg(long)]
        read_only: bool,

        /// Listen on a UNIX domain socket instead of stdio (enables warm `<1 ms` CLI calls).
        /// Pass `--socket` with no value to use `$XDG_RUNTIME_DIR/linux-desktop-mcp.sock`.
        #[arg(long, num_args = 0..=1, default_missing_value = "default")]
        socket: Option<String>,

        /// Do not auto-start the screen-border overlay (also: LINUX_DESKTOP_MCP_NO_OVERLAY=1).
        /// By default the first observe/control call spawns `linux-desktop-mcp overlay`, which
        /// draws a blue (observing) / orange (controlling) / red (stopped) frame on every output.
        #[arg(long)]
        no_overlay: bool,

        /// Only allow input while the focused window is on this workspace (repeatable; also
        /// LINUX_DESKTOP_MCP_ALLOW_WORKSPACES=9,10). `desktop_focus` may only target windows on
        /// these workspaces. Read-only tools are unaffected. Recommended for test runs.
        #[arg(long = "allow-workspace", value_name = "NAME")]
        allow_workspace: Vec<String>,

        /// Screenshots and coordinates only: snapshots carry no accessibility tree, and element
        /// IDs and name targets are refused (also: LINUX_DESKTOP_MCP_VISION_ONLY=1). For apps
        /// without a usable tree, or to compare against classic screenshot agents.
        #[arg(long)]
        vision_only: bool,

        /// Maximum duration in ms for an approved `desktop_request_screen` lease (default 10000,
        /// hard max 30000).
        #[arg(long, default_value_t = 10_000, value_name = "MS")]
        lease_max_ms: u64,

        /// Clicks on buttons with these labels (e.g. "Publish|Save|Post") are refused until the
        /// user approves them through `desktop_request_screen` (also:
        /// LINUX_DESKTOP_MCP_CONFIRM_BEFORE). Matched by element name, or by OCR under the point
        /// for raw coordinates. Keys are not gated.
        #[arg(long = "confirm-before", value_name = "LABELS")]
        confirm_before: Option<String>,
        /// Offer `desktop_tab` on this loopback DevTools port, which you opened with a browser's
        /// --remote-debugging-port (repeatable, or LINUX_DESKTOP_MCP_DEVTOOLS_PORTS=9222,9223)
        #[arg(long = "devtools-port", value_name = "PORT")]
        devtools_port: Vec<u16>,

        /// Let agents read and type in terminals without focusing them (`desktop_terminal`), through
        /// any of `tmux,kitty,wezterm` (also: LINUX_DESKTOP_MCP_TERMINALS). Off by default.
        #[arg(long, value_name = "LIST")]
        terminals: Option<String>,

        /// Disable learned per-app measurement profiles (also: LINUX_DESKTOP_MCP_NO_PROFILES=1).
        #[arg(long)]
        no_profiles: bool,

        /// Give the agent a screen of its own (a headless sway) instead of your desktop: it opens
        /// programs there with `desktop_launch`, and your pointer, focus and clipboard stay yours.
        /// Watch it with `linux-desktop-mcp screen view`. Not a sandbox: programs run as you.
        #[arg(long, num_args = 0..=1, default_missing_value = "default", value_name = "WxH")]
        virtual_screen: Option<String>,
    },

    /// List, watch or use the virtual screens of running servers (`serve --virtual-screen`)
    Screen {
        #[command(subcommand)]
        action: ScreenAction,
    },

    /// Draw the screen-in-use border (blue = observing, orange = controlling, red = stopped).
    /// Normally auto-started by `serve`; single instance, exits when no server is running.
    Overlay,

    /// Show or set where the on-screen status badge goes. By default it picks a free spot itself and
    /// stays there; `auto` returns to that and forgets what it learned.
    Badge {
        /// auto, top, bottom, top-left, top-right, bottom-left or bottom-right
        spot: Option<String>,
    },

    /// Print the bundled agent skill (SKILL.md: how to use these tools with few turns), or install it
    Skill {
        /// Write it into the skill folders of your agents (~/.claude/skills, ~/.agents/skills)
        #[arg(long)]
        install: bool,

        /// Install into this skills folder instead
        #[arg(long, value_name = "SKILLS_DIR", requires = "install")]
        dir: Option<PathBuf>,
    },

    /// Print whether an agent is idle / observing / controlling the screen (or STOPPED)
    Status {
        /// Emit one waybar custom-module JSON line instead of text
        #[arg(long)]
        waybar: bool,

        /// Keep running and print a new line only when the status changes (polls every 250 ms)
        #[arg(long)]
        follow: bool,
    },

    /// Panic stop: block every mutating tool in all running servers until `resume`
    Stop,

    /// Lift the panic stop created by `stop`
    Resume,

    /// Show the overlay session-picker card so you can click a session to hand over the screen.
    /// Never grants a handover by itself: only clicking a session on the overlay grants it.
    Handover,

    /// End any active screen handover and restore your window, workspace, and pointer.
    /// Safe for anyone to run: only ends handovers, never grants or touches step leases.
    Takeback,

    /// Send a fast JSON-RPC tool call to a running `serve --socket` daemon
    Call {
        /// Tool name (e.g. `desktop_list_windows`, `desktop_snapshot`, `desktop_press`)
        tool: String,

        /// JSON object of tool arguments (defaults to `{}`)
        #[arg(default_value = "{}")]
        args: String,

        /// Optional custom UNIX socket path (defaults to `$XDG_RUNTIME_DIR/linux-desktop-mcp.sock`)
        #[arg(long)]
        socket: Option<PathBuf>,

        /// Save any returned screenshot to this file (e.g. /tmp/shot.jpg) so CLI agents can
        /// open it; the printed line then includes the path
        #[arg(long)]
        image_out: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum ScreenAction {
    /// Show the running virtual screens
    List,

    /// Watch a virtual screen in a window (view only)
    View {
        /// Server pid from `screen list` (needed only when several are running)
        #[arg(long)]
        pid: Option<u32>,
    },

    /// Start a program on a virtual screen yourself, e.g. `screen launch -- gedit notes.txt`
    Launch {
        /// Server pid from `screen list` (needed only when several are running)
        #[arg(long)]
        pid: Option<u32>,

        /// Program and arguments
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// `--devtools-port`, or else the environment variable.
fn devtools_ports(given: Vec<u16>) -> Result<Vec<u16>> {
    if !given.is_empty() {
        return Ok(given);
    }
    let var = std::env::var("LINUX_DESKTOP_MCP_DEVTOOLS_PORTS").unwrap_or_default();
    var.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            p.parse()
                .with_context(|| format!("LINUX_DESKTOP_MCP_DEVTOOLS_PORTS: `{p}` is not a port"))
        })
        .collect()
}

// Use blocking stdin on a detached thread. If the daemon disconnects while the
// client holds stdin open, returning from main must not wait for another line.
fn bridge(path: PathBuf) -> Result<()> {
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    let mut socket = UnixStream::connect(&path).with_context(|| {
        format!(
            "Cannot connect to {}. Start linux-desktop-mcp serve --socket",
            path.display()
        )
    })?;
    let peer = rustix::net::sockopt::socket_peercred(&socket)?;
    if peer.uid != rustix::process::geteuid() {
        bail!("Refusing a daemon owned by another user");
    }
    let mut upstream = socket.try_clone()?;
    std::thread::spawn(move || {
        if let Err(err) = io::copy(&mut io::stdin().lock(), &mut upstream) {
            eprintln!("MCP bridge input: {err}");
            let _ = upstream.shutdown(Shutdown::Both);
            std::process::exit(1);
        }
        let _ = upstream.shutdown(Shutdown::Write);
    });
    let mut out = io::stdout().lock();
    let mut buf = [0; 16384];
    loop {
        let n = socket.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        out.write_all(&buf[..n])?;
        out.flush()?;
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Commands::Plugin => {
            let mode = match std::env::var("LINUX_DESKTOP_MCP_SHARED").as_deref() {
                Ok("1") => "bridge",
                Ok("0") | Err(std::env::VarError::NotPresent) => "serve",
                _ => bail!("LINUX_DESKTOP_MCP_SHARED must be 0 or 1"),
            };
            Box::pin(run(Cli::parse_from(["linux-desktop-mcp", mode]))).await
        }
        Commands::Bridge { socket } => {
            bridge(socket.unwrap_or_else(default_socket_path))?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Doctor => {
            let ok = run_doctor().await;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Setup {
            print,
            no_enable,
            read_only,
            allow_workspace,
        } => {
            let ok = linux_desktop_mcp::setup::run_setup(linux_desktop_mcp::setup::SetupOptions {
                print,
                no_enable,
                read_only,
                allow_workspaces: allow_workspace,
            })?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Windows { json } => {
            let backend = detect_backend()?;
            let windows = backend.list_windows().await?;
            if json {
                out_line(&serde_json::to_string_pretty(&windows)?);
            } else if windows.is_empty() {
                out_line(&format!(
                    "No mapped windows found (backend: {}).",
                    backend.name()
                ));
            } else {
                for w in &windows {
                    let focus_mark = if w.focused { "*" } else { " " };
                    out_line(&format!(
                        "{focus_mark} {}  ws={:<4} {:>4},{:<4} {:>4}x{:<4}  [{:<18}] {}",
                        w.id,
                        w.workspace,
                        w.rect.x,
                        w.rect.y,
                        w.rect.width,
                        w.rect.height,
                        w.class,
                        w.title
                    ));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Focus { window_id } => {
            activity::check_stop(&activity::state_dir())?;
            session_lock::check_system_unlocked().await?;
            let backend = detect_backend()?;
            backend.focus_window(&window_id).await?;
            out_line(&format!(
                "Focused window {window_id} via {} backend.",
                backend.name()
            ));
            Ok(ExitCode::SUCCESS)
        }
        Commands::Screenshot { output, region } => {
            let backend = detect_backend()?;
            let parsed_region = match region {
                Some(spec) => Some(parse_region(&spec)?),
                None => None,
            };
            let img = backend.capture_screen(parsed_region).await?;
            let (w, h) = img.dimensions();
            if let Some(path) = output {
                img.save(&path)
                    .with_context(|| format!("Failed to save screenshot to {}", path.display()))?;
                out_line(&format!("Saved {w}x{h} screenshot to {}", path.display()));
            } else {
                out_line(&format!(
                    "Captured {w}x{h} RGB frame via {} backend (pass --output <file.png> to save).",
                    backend.name()
                ));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::TestClick { x, y, button } => {
            let state_dir = activity::state_dir();
            activity::check_stop(&state_dir)?;
            session_lock::check_system_unlocked().await?;
            let backend = detect_backend()?;
            let bounds = backend.desktop_bounds().await?;
            let mut driver = UinputDriver::new(bounds).await?;
            driver.set_stop_dir(state_dir);
            driver.press(x, y, button).await?;
            out_line(&format!(
                "Clicked {:?} at ({x}, {y}) within desktop bounds {:?}.",
                button, bounds
            ));
            Ok(ExitCode::SUCCESS)
        }
        Commands::TestType {
            text,
            clipboard: force_clipboard,
            delay_ms,
        } => {
            let state_dir = activity::state_dir();
            activity::check_stop(&state_dir)?;
            session_lock::check_system_unlocked().await?;
            let backend = detect_backend()?;
            let bounds = backend.desktop_bounds().await?;
            let mut driver = UinputDriver::new(bounds).await?;
            driver.set_stop_dir(state_dir);
            let use_clipboard = force_clipboard || !is_direct_typeable(&text);
            if use_clipboard {
                clipboard::copy_text(&text).await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
                driver
                    .hotkey(&["ctrl".to_string(), "v".to_string()])
                    .await?;
                out_line(&format!(
                    "Pasted {} bytes via clipboard + Ctrl+V.",
                    text.len()
                ));
            } else {
                driver.type_ascii(&text, delay_ms).await?;
                out_line(&format!(
                    "Typed {} ASCII chars via /dev/uinput.",
                    text.chars().count()
                ));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::TestHotkey { keys } => {
            let state_dir = activity::state_dir();
            activity::check_stop(&state_dir)?;
            session_lock::check_system_unlocked().await?;
            let backend = detect_backend()?;
            let bounds = backend.desktop_bounds().await?;
            let mut driver = UinputDriver::new(bounds).await?;
            driver.set_stop_dir(state_dir);
            driver.hotkey(&keys).await?;
            out_line(&format!("Sent hotkey chord: {}", keys.join("+")));
            Ok(ExitCode::SUCCESS)
        }
        Commands::Inspect {
            window,
            output,
            max_elements,
            max_depth,
            json,
        } => {
            let backend = detect_backend()?;
            let (windows, a11y) = tokio::join!(backend.list_windows(), A11yClient::connect());
            let windows = windows?;
            let a11y = a11y?;

            let target_window = match window.as_deref() {
                Some("all") => None,
                Some(spec) => {
                    let lower = spec.to_ascii_lowercase();
                    let found = windows.iter().find(|w| {
                        w.id == spec
                            || w.class.to_ascii_lowercase().contains(&lower)
                            || w.title.to_ascii_lowercase().contains(&lower)
                    });
                    if found.is_none() {
                        bail!("No mapped window matched `{spec}`");
                    }
                    found
                }
                None => windows.iter().find(|w| w.focused),
            };

            let t0 = Instant::now();
            let snap = a11y
                .snapshot_window_in(target_window, &windows, max_elements, max_depth)
                .await?;
            let walk_ms = t0.elapsed().as_secs_f64() * 1000.0;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(snap.elements.elements())?
                );
            } else {
                let win_desc = match target_window {
                    Some(w) => format!("[{}] {} ({})", w.class, w.title, w.id),
                    None => "all registered AT-SPI2 apps".to_string(),
                };
                println!(
                    "Window: {win_desc}\nAT-SPI2 app: {} | visited={} | elements={} | walk={walk_ms:.2}ms | ~{} tokens\n",
                    snap.matched_app.as_deref().unwrap_or("(none)"),
                    snap.visited_nodes,
                    snap.elements.len(),
                    snap.elements.estimated_tokens()
                );
                print!("{}", snap.elements.to_verbose_text());
            }

            if let Some(path) = output {
                let (img_res, bounds_res) =
                    tokio::join!(backend.capture_screen(None), backend.desktop_bounds());
                let mut img = img_res?;
                let (img_w, img_h) = img.dimensions();
                let bounds = bounds_res.unwrap_or_else(|_| Rect::new(0, 0, img_w, img_h));
                let sx = f64::from(img_w) / f64::from(bounds.width.max(1));
                let sy = f64::from(img_h) / f64::from(bounds.height.max(1));
                let t_som = Instant::now();
                som::annotate_in_place_transformed(
                    &mut img,
                    snap.elements.elements(),
                    bounds.x,
                    bounds.y,
                    sx,
                    sy,
                );
                let som_ms = t_som.elapsed().as_secs_f64() * 1000.0;
                img.save(&path).with_context(|| {
                    format!("Failed to save annotated PNG to {}", path.display())
                })?;
                eprintln!(
                    "Saved Set-of-Mark annotated screenshot ({} elements, overlay={som_ms:.2}ms) to {}",
                    snap.elements.len(),
                    path.display()
                );
            }

            Ok(ExitCode::SUCCESS)
        }
        Commands::Bench { runs, skip_pointer } => {
            run_bench(runs.max(1), skip_pointer).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Serve {
            read_only,
            socket,
            no_overlay,
            allow_workspace,
            vision_only,
            lease_max_ms,
            confirm_before,
            devtools_port,
            terminals,
            no_profiles,
            virtual_screen,
        } => {
            if lease_max_ms == 0
                || lease_max_ms > linux_desktop_mcp::mcp::screen_request::HARD_LEASE_MAX_MS
            {
                bail!(
                    "--lease-max-ms must be between 1 and {}",
                    linux_desktop_mcp::mcp::screen_request::HARD_LEASE_MAX_MS
                );
            }
            // Kept until the server ends; dropping it closes the screen and everything on it.
            let _screen = match virtual_screen {
                Some(size) => {
                    if !allow_workspace.is_empty() {
                        bail!(
                            "--allow-workspace is for your own desktop; a server with --virtual-screen never touches it"
                        );
                    }
                    let (w, h) = screen::parse_size(&size)?;
                    Some(screen::VirtualScreen::start(w, h).context("--virtual-screen")?)
                }
                None => None,
            };
            let on_screen = _screen.is_some();
            let mut server = McpServer::new(read_only)?;
            server.set_lease_max_ms(lease_max_ms);
            if let Some(spec) =
                confirm_before.or_else(|| std::env::var("LINUX_DESKTOP_MCP_CONFIRM_BEFORE").ok())
            {
                server.set_confirm_before(&spec);
            }
            server.set_devtools_ports(devtools_ports(devtools_port)?);
            if let Some(spec) =
                terminals.or_else(|| std::env::var("LINUX_DESKTOP_MCP_TERMINALS").ok())
            {
                server.set_terminals(Terminals::parse(&spec)?);
            }
            if no_profiles || std::env::var("LINUX_DESKTOP_MCP_NO_PROFILES").as_deref() == Ok("1") {
                server.set_profiles_enabled(false);
            }
            let (ws_explicit, raw_allowed) = if !allow_workspace.is_empty() {
                (true, allow_workspace)
            } else if let (false, Ok(env_val)) = (
                on_screen,
                std::env::var("LINUX_DESKTOP_MCP_ALLOW_WORKSPACES"),
            ) {
                (true, vec![env_val])
            } else {
                (false, Vec::new())
            };
            let parsed_allowed: Vec<String> = raw_allowed
                .into_iter()
                .flat_map(|v| {
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .collect::<Vec<_>>()
                })
                .filter(|s| !s.is_empty())
                .collect();
            if ws_explicit && parsed_allowed.is_empty() {
                bail!("Workspace allow-list was specified but contained no valid workspace names");
            }
            server.set_allowed_workspaces(parsed_allowed);
            server.set_vision_only(
                vision_only
                    || std::env::var("LINUX_DESKTOP_MCP_VISION_ONLY").is_ok_and(|v| v == "1"),
            );
            let overlay_disabled =
                std::env::var("LINUX_DESKTOP_MCP_NO_OVERLAY").is_ok_and(|v| v == "1");
            server.enable_activity(!no_overlay && !overlay_disabled);
            let result = {
                let serve = async {
                    if let Some(sock_arg) = socket {
                        let path = if sock_arg == "default" {
                            default_socket_path()
                        } else {
                            PathBuf::from(sock_arg)
                        };
                        server.run_unix_socket(&path).await
                    } else {
                        server.run_stdio().await
                    }
                };
                tokio::select! {
                    r = serve => r,
                    () = shutdown_signal() => Ok(()),
                }
            };
            server.shutdown();
            result?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Screen { action } => {
            match action {
                ScreenAction::List => {
                    let all = screen::list()?;
                    if all.is_empty() {
                        out_line("No virtual screens are running.");
                    }
                    for s in all {
                        out_line(&format!(
                            "pid {}  {}x{}  {}",
                            s.pid,
                            s.width,
                            s.height,
                            s.runtime_dir.display()
                        ));
                    }
                }
                ScreenAction::View { pid } => {
                    linux_desktop_mcp::screen_view::run(&screen::pick(pid)?)?;
                }
                ScreenAction::Launch { pid, argv } => {
                    let env = screen::pick(pid)?;
                    let (child, log) = env.launch_detached(&argv)?;
                    out_line(&format!(
                        "Started `{}` (pid {child}) on the virtual screen of pid {}. Its output goes to {}.",
                        argv[0],
                        env.pid,
                        log.display()
                    ));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Overlay => {
            // Blocking Wayland loop; nothing else runs on this thread.
            linux_desktop_mcp::overlay::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Badge { spot } => {
            use clap::ValueEnum;
            use linux_desktop_mcp::overlay::placement::{Memory, Spot};
            let path = Memory::path();
            let mut memory = Memory::load(&path);
            if let Some(spot) = spot {
                memory = Memory::default();
                if spot != "auto" {
                    memory.fixed = Some(Spot::from_str(&spot, true).map_err(|_| {
                        anyhow::anyhow!(
                            "Unknown spot `{spot}` (auto, top, bottom, top-left, top-right, bottom-left, bottom-right)"
                        )
                    })?);
                }
                memory.save(&path)?;
            }
            out_line(&match memory.fixed.and_then(|s| s.to_possible_value()) {
                Some(v) => format!(
                    "badge: {} (used from the next time it appears)",
                    v.get_name()
                ),
                None => "badge: auto (a free spot, kept while the layout stays the same)".into(),
            });
            Ok(ExitCode::SUCCESS)
        }
        Commands::Skill { install, dir } => {
            use linux_desktop_mcp::skill;
            if !install {
                out_line(skill::SKILL_MD.trim_end());
                return Ok(ExitCode::SUCCESS);
            }
            let dirs = match dir {
                Some(dir) => vec![dir],
                None => {
                    let home = std::env::var_os("HOME")
                        .filter(|h| !h.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("HOME is not set; pass --dir"))?;
                    skill::default_dirs(std::path::Path::new(&home))
                }
            };
            for dir in dirs {
                out_line(&skill::install(&dir)?);
            }
            out_line("Restart your agent app to load it.");
            Ok(ExitCode::SUCCESS)
        }
        Commands::Status { waybar, follow } => {
            let dir = activity::state_dir();
            let render = |agg: &activity::Aggregate| {
                if waybar {
                    activity::waybar_json(agg)
                } else {
                    activity::status_line(agg)
                }
            };
            let mut last = render(&activity::aggregate(&dir));
            out_line(&last);
            if follow {
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let line = render(&activity::aggregate(&dir));
                    if line != last {
                        out_line(&line);
                        last = line;
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Stop => {
            let dir = activity::state_dir();
            if activity::engage_stop(&dir)? {
                println!(
                    "Panic stop ENGAGED: all mutating desktop tools are blocked. Run `linux-desktop-mcp resume` to lift it."
                );
            } else {
                println!("Panic stop was already engaged.");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Resume => {
            let dir = activity::state_dir();
            if activity::release_stop(&dir)? {
                println!("Panic stop lifted: desktop input tools are enabled again.");
            } else {
                println!("Panic stop was not engaged.");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Handover => {
            let dir = activity::state_dir();
            if activity::stop_active(&dir) {
                println!("Panic stop is active; run `linux-desktop-mcp resume` first.");
                return Ok(ExitCode::FAILURE);
            }
            let agg = activity::aggregate(&dir);
            if agg.active_lease.as_ref().is_some_and(|l| l.handover) {
                println!(
                    "A handover is already active; run `linux-desktop-mcp takeback` to take the screen back."
                );
                return Ok(ExitCode::SUCCESS);
            }
            // Ask every live daemon to issue its own in-memory picker token and publish it to
            // `state-<pid>.json` for the overlay. This ONLY opens the picker card; it NEVER grants
            // a handover.
            let opened_candidates =
                linux_desktop_mcp::mcp::screen_request::send_open_picker_all(&dir);
            if opened_candidates == 0 {
                println!("No connected agent sessions with a window are available for handover.");
                return Ok(ExitCode::SUCCESS);
            }
            if !linux_desktop_mcp::overlay::overlay_running(&dir) {
                activity::spawn_overlay_detached(&dir);
            }
            println!(
                "Handover picker shown on overlay ({opened_candidates} session(s)); click one on the card to hand over your screen."
            );
            Ok(ExitCode::SUCCESS)
        }
        Commands::Takeback => {
            let dir = activity::state_dir();
            let ended = linux_desktop_mcp::mcp::screen_request::send_takeback_all(&dir);
            if ended > 0 {
                println!("Handover ended; screen restored.");
            } else {
                println!("No active handover.");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Call {
            tool,
            args,
            socket,
            image_out,
        } => {
            let path = socket.unwrap_or_else(default_socket_path);
            let parsed_args: serde_json::Value =
                serde_json::from_str(&args).context("Invalid JSON in `args`")?;
            let resp = call_unix_socket(&path, &tool, parsed_args).await?;
            if let Some(content) = resp
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
            {
                for item in content {
                    if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                            out_line(text);
                        }
                    } else if item.get("type").and_then(|t| t.as_str()) == Some("image") {
                        let mime = item
                            .get("mimeType")
                            .and_then(|m| m.as_str())
                            .unwrap_or("image");
                        let data = item.get("data").and_then(|d| d.as_str()).unwrap_or("");
                        match &image_out {
                            Some(out) => {
                                use base64::Engine as _;
                                let bytes = base64::engine::general_purpose::STANDARD
                                    .decode(data)
                                    .context("Invalid base64 image from daemon")?;
                                std::fs::write(out, &bytes).with_context(|| {
                                    format!("Failed to write image to {}", out.display())
                                })?;
                                out_line(&format!(
                                    "[image: {mime}, {:.1} KB saved to {}]",
                                    (bytes.len() as f64) / 1024.0,
                                    out.display()
                                ));
                            }
                            None => out_line(&format!(
                                "[image: {mime}, {:.1} KB base64; pass --image-out <file> to save it]",
                                (data.len() as f64) / 1024.0
                            )),
                        }
                    }
                }
                if resp["result"].get("isError").and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(ExitCode::FAILURE);
                }
            } else {
                out_line(&serde_json::to_string_pretty(&resp)?);
                return Ok(ExitCode::FAILURE);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Resolves on Ctrl-C or SIGTERM so `serve` can remove its activity state file.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = async {
            match term.as_mut() {
                Some(t) => { t.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}

async fn run_bench(runs: usize, skip_pointer: bool) -> Result<()> {
    let backend = detect_backend()?;
    println!(
        "linux-desktop-mcp bench (backend={}, runs={runs})\n",
        backend.name()
    );

    // 1. Warm desktop_bounds() latency (1 unmeasured warmup)
    let mut bounds = backend.desktop_bounds().await?;
    let mut bounds_ms = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        bounds = backend.desktop_bounds().await?;
        bounds_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    print_metric("desktop_bounds (warm)", &mut bounds_ms, "ms");

    // 2. Warm list_windows() latency (1 unmeasured warmup)
    let mut windows = backend.list_windows().await?;
    let mut win_ms = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        windows = backend.list_windows().await?;
        win_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    print_metric(
        &format!("list_windows (warm, {} win)", windows.len()),
        &mut win_ms,
        "ms",
    );

    // 3. Warm full-screen capture_screen() latency (1 unmeasured warmup)
    let mut last_img = backend.capture_screen(None).await?;
    let mut cap_ms = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        last_img = backend.capture_screen(None).await?;
        cap_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let dims = last_img.dimensions();
    print_metric(
        &format!("capture_screen ({}x{})", dims.0, dims.1),
        &mut cap_ms,
        "ms",
    );

    // 3b. Warm downscaled 1280px capture_screen_scaled() via `grim -s`
    if bounds.width > 1280 {
        let scale = 1280.0 / f64::from(bounds.width);
        let mut scaled_img = backend.capture_screen_scaled(None, Some(scale)).await?;
        let mut scaled_ms = Vec::with_capacity(runs);
        for _ in 0..runs {
            let t0 = Instant::now();
            scaled_img = backend.capture_screen_scaled(None, Some(scale)).await?;
            scaled_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let sdims = scaled_img.dimensions();
        print_metric(
            &format!("capture_scaled ({}x{})", sdims.0, sdims.1),
            &mut scaled_ms,
            "ms",
        );
    }

    // 4. Live AT-SPI2 walk + in-place Set-of-Mark overlay latency
    if let Ok(a11y) = A11yClient::connect().await {
        // Pick an accessible window (prefer focused, else any window matching an AT-SPI2 app, else all)
        let focused = windows.iter().find(|w| w.focused);
        let probe = a11y
            .snapshot_window(focused, DEFAULT_MAX_ELEMENTS, DEFAULT_MAX_DEPTH)
            .await?;
        let target = if !probe.elements.is_empty() {
            focused
        } else {
            None
        };

        let mut a11y_ms = Vec::with_capacity(runs);
        let mut som_us = Vec::with_capacity(runs);
        let mut last_snap = probe;

        for _ in 0..runs {
            let t0 = Instant::now();
            last_snap = a11y
                .snapshot_window(target, DEFAULT_MAX_ELEMENTS, DEFAULT_MAX_DEPTH)
                .await?;
            a11y_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            let t_som = Instant::now();
            som::annotate_in_place(&mut last_img, last_snap.elements.elements());
            som_us.push(t_som.elapsed().as_secs_f64() * 1_000_000.0);
        }

        print_metric(
            &format!(
                "a11y_walk ({} els, {} visited)",
                last_snap.elements.len(),
                last_snap.visited_nodes
            ),
            &mut a11y_ms,
            "ms",
        );
        print_metric("som_annotate (in-place)", &mut som_us, "us");
        println!(
            "  {:<34} {} bytes (~{} tokens)",
            "snapshot_size (verbose text)",
            last_snap.elements.to_verbose_text().len(),
            last_snap.elements.estimated_tokens()
        );
        let compact = last_snap.elements.to_compact_text(false);
        println!(
            "  {:<34} {} bytes (~{} tokens)",
            "snapshot_size (new compact)",
            compact.len(),
            compact.len().div_ceil(4)
        );
    }

    // 5. /dev/uinput init + warm move latency + pixel accuracy (5 points, non-destructive)
    if !skip_pointer {
        let t_init = Instant::now();
        let mut driver = UinputDriver::new(bounds).await?;
        let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;
        println!(
            "  {:<34} {:>8.2} ms (includes 120ms udev settle)",
            "uinput_init (one-time)", init_ms
        );

        let hypr = HyprlandBackend::from_env().ok();
        let orig_pos = match &hypr {
            Some(h) => h.cursor_pos().await.ok(),
            None => None,
        };

        let targets = [
            (
                bounds.x + (bounds.width as i32) / 5,
                bounds.y + (bounds.height as i32) / 5,
            ),
            (
                bounds.x + (bounds.width as i32) / 2,
                bounds.y + (bounds.height as i32) / 2,
            ),
            (
                bounds.x + (bounds.width as i32) * 4 / 5,
                bounds.y + (bounds.height as i32) / 4,
            ),
            (
                bounds.x + (bounds.width as i32) / 3,
                bounds.y + (bounds.height as i32) * 3 / 4,
            ),
            (
                bounds.x + (bounds.width as i32) * 2 / 3,
                bounds.y + (bounds.height as i32) * 2 / 3,
            ),
        ];

        let mut move_us = Vec::with_capacity(targets.len());
        let mut max_err_px = 0.0f64;
        let mut sum_err_px = 0.0f64;
        let mut measured_pts = 0usize;

        for &(tx, ty) in &targets {
            let t0 = Instant::now();
            driver.move_to(tx, ty)?;
            move_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);

            if let Some(h) = &hypr {
                tokio::time::sleep(Duration::from_millis(15)).await;
                if let Ok((ax, ay)) = h.cursor_pos().await {
                    let dx = (ax - tx) as f64;
                    let dy = (ay - ty) as f64;
                    let dist = (dx * dx + dy * dy).sqrt();
                    max_err_px = max_err_px.max(dist);
                    sum_err_px += dist;
                    measured_pts += 1;
                }
            }
        }

        if let Some((ox, oy)) = orig_pos {
            let _ = driver.move_to(ox, oy);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        print_metric("uinput_move_to (warm)", &mut move_us, "us");
        if measured_pts > 0 {
            let mean_err = sum_err_px / (measured_pts as f64);
            println!(
                "  {:<34} mean={:.2} px  max={:.2} px  (across {measured_pts} points)",
                "cursor_accuracy (Hyprland)", mean_err, max_err_px
            );
        }
    }

    // 6. Process footprint from /proc/self/status
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let mut vm_hwm = None;
        let mut threads = None;
        for line in status.lines() {
            if let Some(v) = line.strip_prefix("VmHWM:") {
                vm_hwm = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("Threads:") {
                threads = Some(v.trim().to_string());
            }
        }
        println!(
            "\nFootprint: peak_rss={}  threads={}",
            vm_hwm.as_deref().unwrap_or("?"),
            threads.as_deref().unwrap_or("?")
        );
    }

    Ok(())
}

fn print_metric(label: &str, samples: &mut [f64], unit: &str) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let min = samples[0];
    let p50 = samples[samples.len() / 2];
    let max = samples[samples.len() - 1];
    println!(
        "  {:<34} min={:>7.2} {unit}  p50={:>7.2} {unit}  max={:>7.2} {unit}",
        label, min, p50, max
    );
}

fn parse_region(spec: &str) -> Result<Rect> {
    let parts: Vec<&str> = spec.split(',').collect();
    if parts.len() != 4 {
        bail!("Invalid region `{spec}`: expected `x,y,width,height`");
    }
    let x: i32 = parts[0].trim().parse().context("Invalid region x")?;
    let y: i32 = parts[1].trim().parse().context("Invalid region y")?;
    let width: u32 = parts[2].trim().parse().context("Invalid region width")?;
    let height: u32 = parts[3].trim().parse().context("Invalid region height")?;
    let rect = Rect::new(x, y, width, height);
    if !rect.is_non_empty() {
        bail!("Region width and height must both be > 0");
    }
    Ok(rect)
}
