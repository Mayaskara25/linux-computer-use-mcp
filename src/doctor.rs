use std::env;
use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::backends::{CompositorKind, detect_backend, detect_compositor};

const COMPOSITOR_TIMEOUT: Duration = Duration::from_secs(5);
const DBUS_TIMEOUT: Duration = Duration::from_secs(3);
const OVERLAY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    fn badge(self) -> &'static str {
        match self {
            Self::Ok => "[OK]  ",
            Self::Warn => "[WARN]",
            Self::Fail => "[FAIL]",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    pub fix: Option<String>,
}

/// Run all environment readiness checks and print a structured report.
/// Returns `true` if there are no `Fail` results.
pub async fn run_doctor() -> bool {
    let kind = detect_compositor();
    let session_fut = async {
        match tokio::time::timeout(DBUS_TIMEOUT, zbus::Connection::session()).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!("timed out after {}s", DBUS_TIMEOUT.as_secs())),
        }
    };

    let (compositor, overlay_support, session_res, lock_state) = tokio::join!(
        check_compositor(&kind),
        check_overlay_support(&kind),
        session_fut,
        check_lock_state()
    );

    let (at_spi2, a11y_status) = match &session_res {
        Ok(session) => tokio::join!(check_at_spi2(session), check_a11y_status(session)),
        Err(err) => (
            CheckResult {
                name: "AT-SPI2 Accessibility Bus",
                status: CheckStatus::Fail,
                detail: format!("Cannot connect to session D-Bus: {err}"),
                fix: Some(
                    "Ensure `DBUS_SESSION_BUS_ADDRESS` is set in your desktop session.".to_string(),
                ),
            },
            CheckResult {
                name: "Accessibility flag (org.a11y.Status IsEnabled)",
                status: CheckStatus::Warn,
                detail: format!("session D-Bus unavailable: {err}"),
                fix: None,
            },
        ),
    };

    let daemon_socket = check_daemon_socket().await;
    let mut checks = vec![
        compositor,
        check_uinput(),
        at_spi2,
        a11y_status,
        overlay_support,
        check_overlay_running(),
        check_stop_state(),
        lock_state,
        daemon_socket,
    ];
    if env::var("NO_AT_BRIDGE").as_deref() == Ok("1") {
        checks.push(CheckResult {
            name: "GTK accessibility bridge",
            status: CheckStatus::Warn,
            detail: "NO_AT_BRIDGE=1 can hide GTK3 controls even when the AT-SPI registry is active".into(),
            fix: Some("Launch the target app with `env -u NO_AT_BRIDGE <app>` and restart any existing instance.".into()),
        });
    }
    checks.extend(tool_checks_for_compositor(&kind));
    if kind == CompositorKind::Kde {
        checks.extend(check_kde_features(&session_res).await);
    }
    if kind == CompositorKind::Gnome {
        checks.push(check_gnome_extension().await);
    }
    checks.push(check_tool(
        "OCR engine (tesseract, optional)",
        "tesseract",
        false,
        "Install `tesseract` with English data for `desktop_ocr` (e.g. `sudo pacman -S tesseract tesseract-data-eng` or `sudo apt install tesseract-ocr tesseract-ocr-eng`).",
    ));

    checks.push(check_tool(
        "Virtual screen (sway, optional)",
        "sway",
        false,
        "Install `sway` for `serve --virtual-screen`, a screen of the agent's own (e.g. `sudo pacman -S sway` or `sudo apt install sway`).",
    ));
    for tool in ["dbus-daemon", "setpriv"] {
        // Present on practically every distribution: worth a line only when missing.
        if find_in_path("sway").is_some() && find_in_path(tool).is_none() {
            checks.push(check_tool(
                "Virtual screen helper",
                tool,
                false,
                "`serve --virtual-screen` needs `dbus-daemon` (package dbus) and `setpriv` (package util-linux).",
            ));
        }
    }

    checks.push(check_tool(
        "saathi (optional companion)",
        "saathi",
        false,
        "Optional: install `saathi` for the voice/CLI assistant that talks to this daemon.",
    ));

    println!("linux-desktop-mcp doctor\n");
    let mut ok_count = 0usize;
    let mut warn_count = 0usize;
    let mut fail_count = 0usize;

    for check in &checks {
        match check.status {
            CheckStatus::Ok => ok_count += 1,
            CheckStatus::Warn => warn_count += 1,
            CheckStatus::Fail => fail_count += 1,
        }
        println!("{} {}: {}", check.status.badge(), check.name, check.detail);
        if let Some(fix) = &check.fix {
            for line in fix.lines() {
                println!("       -> {line}");
            }
        }
    }

    println!("\nSummary: {ok_count} ok, {warn_count} warnings, {fail_count} failed.");
    fail_count == 0
}

fn tool_checks_for_compositor(kind: &CompositorKind) -> Vec<CheckResult> {
    match kind {
        CompositorKind::Hyprland | CompositorKind::Sway | CompositorKind::Ferron => vec![
            check_tool(
                "Screen capture (grim)",
                "grim",
                true,
                "Install `grim` (e.g. `sudo pacman -S grim` or `sudo apt install grim`).",
            ),
            check_tool(
                "Clipboard helper (wl-copy)",
                "wl-copy",
                false,
                "Install `wl-clipboard` (e.g. `sudo pacman -S wl-clipboard` or `sudo apt install wl-clipboard`) for Unicode paste fallback.",
            ),
        ],
        CompositorKind::Gnome | CompositorKind::Kde | CompositorKind::WaylandOther(_) => {
            vec![check_tool(
                "Clipboard helper (wl-copy)",
                "wl-copy",
                false,
                "Install `wl-clipboard` (e.g. `sudo pacman -S wl-clipboard` or `sudo apt install wl-clipboard`) for Unicode paste fallback.",
            )]
        }
        CompositorKind::X11 => vec![
            check_tool(
                "X11 window list (wmctrl)",
                "wmctrl",
                true,
                "Install `wmctrl` (e.g. `sudo pacman -S wmctrl` or `sudo apt install wmctrl`).",
            ),
            check_tool(
                "X11 window control (xdotool)",
                "xdotool",
                true,
                "Install `xdotool` (e.g. `sudo pacman -S xdotool` or `sudo apt install xdotool`).",
            ),
            check_any_tool(
                "Screen capture (import / scrot)",
                &["import", "scrot"],
                true,
                "Install ImageMagick (`import`, recommended) or `scrot` for X11 screenshots.",
            ),
            check_tool(
                "Clipboard helper (xclip)",
                "xclip",
                false,
                "Install `xclip` (e.g. `sudo pacman -S xclip` or `sudo apt install xclip`) for Unicode paste fallback on X11.",
            ),
        ],
        CompositorKind::Unknown => Vec::new(),
    }
}

async fn check_overlay_support(kind: &CompositorKind) -> CheckResult {
    if *kind == CompositorKind::Gnome
        && let Ok(Some(api @ 2..)) = crate::backends::gnome::GnomeBackend::new()
            .extension_version()
            .await
    {
        let card = if api >= 3 { " and Allow/Deny card" } else { "" };
        return CheckResult {
            name: "Overlay support",
            status: CheckStatus::Ok,
            detail: format!(
                "the GNOME Shell extension draws the border, status, Stop button{card} (no canvas)"
            ),
            fix: None,
        };
    }
    let name = "Overlay support (wlr-layer-shell)";
    if !env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        return CheckResult {
            name,
            status: CheckStatus::Warn,
            detail:
                "no WAYLAND_DISPLAY; the border overlay falls back to notify-send notifications"
                    .to_string(),
            fix: None,
        };
    }

    let probe = tokio::time::timeout(
        OVERLAY_PROBE_TIMEOUT,
        tokio::task::spawn_blocking(crate::overlay::layer_shell_available),
    )
    .await;

    match probe {
        Ok(Ok(Ok(true))) => CheckResult {
            name,
            status: CheckStatus::Ok,
            detail: "compositor advertises zwlr_layer_shell_v1 (screen border available)"
                .to_string(),
            fix: None,
        },
        Ok(Ok(Ok(false))) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail:
                "compositor lacks zwlr_layer_shell_v1; falling back to notify-send notifications"
                    .to_string(),
            fix: Some(
                "Install `libnotify` (notify-send) so the fallback notifications work.".to_string(),
            ),
        },
        Ok(Ok(Err(err))) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: format!("could not query Wayland globals: {err:#}"),
            fix: None,
        },
        Ok(Err(err)) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: format!("Wayland probe task failed: {err}"),
            fix: None,
        },
        Err(_) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: format!(
                "timed out querying Wayland globals after {}s",
                OVERLAY_PROBE_TIMEOUT.as_secs()
            ),
            fix: None,
        },
    }
}

fn check_overlay_running() -> CheckResult {
    let dir = crate::activity::state_dir();
    let running = crate::overlay::overlay_running(&dir);
    CheckResult {
        name: "Overlay process",
        status: CheckStatus::Ok,
        detail: if running {
            "running (lock held)".to_string()
        } else {
            "not running (auto-starts on first agent activity; `linux-desktop-mcp overlay` to start manually)"
                .to_string()
        },
        fix: None,
    }
}

fn check_stop_state() -> CheckResult {
    let dir = crate::activity::state_dir();
    if crate::activity::stop_active(&dir) {
        CheckResult {
            name: "Panic stop",
            status: CheckStatus::Warn,
            detail: format!(
                "ENGAGED ({}); all mutating tools are blocked",
                dir.join("STOP").display()
            ),
            fix: Some("Run `linux-desktop-mcp resume` to re-enable input.".to_string()),
        }
    } else {
        CheckResult {
            name: "Panic stop",
            status: CheckStatus::Ok,
            detail: "not engaged".to_string(),
            fix: None,
        }
    }
}

async fn check_lock_state() -> CheckResult {
    let (state, detail) = crate::session_lock::probe_system_detail().await;
    match state {
        crate::session_lock::LockState::Locked => CheckResult {
            name: "Session lock",
            status: CheckStatus::Warn,
            detail: format!("LOCKED ({detail}); all mutating tools are blocked"),
            fix: Some("Unlock the screen before sending mutating input.".to_string()),
        },
        crate::session_lock::LockState::Unlocked => CheckResult {
            name: "Session lock",
            status: CheckStatus::Ok,
            detail,
            fix: None,
        },
        crate::session_lock::LockState::Unknown => CheckResult {
            name: "Session lock",
            status: CheckStatus::Warn,
            detail,
            fix: None,
        },
    }
}

/// `desktopProtocol` from a JSON-RPC `initialize` reply line, if present.
pub(crate) fn parse_handshake_protocol(line: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    v.pointer("/result/desktopProtocol")?.as_u64()
}

/// Is a `serve --socket` daemon answering on the default socket, and which `desktopProtocol`?
async fn check_daemon_socket() -> CheckResult {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    const NAME: &str = "Daemon socket";
    let path = crate::mcp::default_socket_path();
    let fix = "Run `linux-desktop-mcp setup` to install and start the systemd user service, or `linux-desktop-mcp serve --socket`.";
    if !path.exists() {
        return CheckResult {
            name: NAME,
            status: CheckStatus::Warn,
            detail: format!("no daemon socket at {} (optional)", path.display()),
            fix: Some(fix.to_string()),
        };
    }
    let probe = async {
        let stream = tokio::net::UnixStream::connect(&path).await?;
        let (rd, mut wr) = stream.into_split();
        wr.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"doctor\"}}}\n",
        )
        .await?;
        let mut line = String::new();
        BufReader::new(rd).read_line(&mut line).await?;
        Ok::<_, std::io::Error>(line)
    };
    match tokio::time::timeout(OVERLAY_PROBE_TIMEOUT, probe).await {
        Ok(Ok(line)) => match parse_handshake_protocol(&line) {
            Some(v) if v == u64::from(crate::mcp::DESKTOP_PROTOCOL_VERSION) => CheckResult {
                name: NAME,
                status: CheckStatus::Ok,
                detail: format!("{} answers, desktopProtocol {v}", path.display()),
                fix: None,
            },
            Some(v) => CheckResult {
                name: NAME,
                status: CheckStatus::Fail,
                detail: format!(
                    "{} answers desktopProtocol {v}, this binary speaks {}",
                    path.display(),
                    crate::mcp::DESKTOP_PROTOCOL_VERSION
                ),
                fix: Some("Restart the daemon so it runs this binary: `systemctl --user restart linux-desktop-mcp`.".to_string()),
            },
            None => CheckResult {
                name: NAME,
                status: CheckStatus::Warn,
                detail: format!(
                    "{} answers but without desktopProtocol (pre-0.3 daemon?)",
                    path.display()
                ),
                fix: Some("Restart the daemon with the current binary.".to_string()),
            },
        },
        Ok(Err(err)) => CheckResult {
            name: NAME,
            status: CheckStatus::Warn,
            detail: format!("{} exists but did not answer: {err} (stale socket?)", path.display()),
            fix: Some(fix.to_string()),
        },
        Err(_) => CheckResult {
            name: NAME,
            status: CheckStatus::Warn,
            detail: format!("{} did not answer within 2s", path.display()),
            fix: Some(fix.to_string()),
        },
    }
}

fn compositor_fix_hint(kind: &CompositorKind) -> String {
    match kind {
        CompositorKind::Hyprland => {
            "Ensure you are running inside an active Hyprland session (`HYPRLAND_INSTANCE_SIGNATURE` set) and `hyprctl` is on PATH."
                .to_string()
        }
        CompositorKind::Ferron => "Run inside Ferron with NIRI_SOCKET pointing to its IPC socket.".to_string(),
        CompositorKind::Sway => {
            "Ensure you are running inside an active Sway session (`SWAYSOCK` set) and `swaymsg` is on PATH."
                .to_string()
        }
        CompositorKind::Gnome => {
            "Run `linux-desktop-mcp setup` to install the Shell extension, then log out and back in. Screenshots need `xdg-desktop-portal-gnome`."
                .to_string()
        }
        CompositorKind::Kde => {
            "Ensure `kwin_wayland` exposes `org.kde.KWin /Scripting` on the session D-Bus, and `xdg-desktop-portal-kde` is running for portal fallback."
                .to_string()
        }
        CompositorKind::X11 => {
            "Ensure `DISPLAY` is active and both `wmctrl` and `xdotool` are installed."
                .to_string()
        }
        CompositorKind::WaylandOther(_) | CompositorKind::Unknown => {
            "Supported backends: Hyprland, Sway, Ferron, GNOME/KDE portal, and X11.".to_string()
        }
    }
}

async fn check_compositor(kind: &CompositorKind) -> CheckResult {
    match kind {
        CompositorKind::Hyprland
        | CompositorKind::Sway
        | CompositorKind::Ferron
        | CompositorKind::Gnome
        | CompositorKind::Kde
        | CompositorKind::X11 => match detect_backend() {
            Ok(backend) => {
                let query = tokio::time::timeout(COMPOSITOR_TIMEOUT, async {
                    tokio::join!(backend.screen_size(), backend.list_windows())
                })
                .await;

                match query {
                    Ok((Ok((w, h)), Ok(windows))) => match kind {
                        CompositorKind::Kde if backend.name() == "kde" => CheckResult {
                            name: "Compositor",
                            status: CheckStatus::Ok,
                            detail: format!(
                                "{kind} — KWin scripting active ({w}x{h}, {} mapped window(s))",
                                windows.len()
                            ),
                            fix: None,
                        },
                        CompositorKind::Kde => CheckResult {
                            name: "Compositor",
                            status: CheckStatus::Warn,
                            detail: format!(
                                "{kind} — KWin scripting unreachable; fell back to {} ({w}x{h}; no window list/focus)",
                                backend.name()
                            ),
                            fix: Some(compositor_fix_hint(kind)),
                        },
                        CompositorKind::Gnome if backend.supports_window_events() => CheckResult {
                            name: "Compositor",
                            status: CheckStatus::Ok,
                            detail: format!(
                                "{kind} — Shell extension active ({w}x{h}, {} mapped window(s))",
                                windows.len()
                            ),
                            fix: None,
                        },
                        CompositorKind::Gnome => CheckResult {
                            name: "Compositor",
                            status: CheckStatus::Warn,
                            detail: format!(
                                "{kind} — screenshots and background input only ({w}x{h}; no window list/focus without the Shell extension)"
                            ),
                            fix: Some(compositor_fix_hint(kind)),
                        },
                        _ => CheckResult {
                            name: "Compositor",
                            status: CheckStatus::Ok,
                            detail: format!(
                                "{kind} — IPC active ({w}x{h}, {} mapped window(s))",
                                windows.len()
                            ),
                            fix: None,
                        },
                    },
                    Ok((Err(e), _)) | Ok((_, Err(e))) => CheckResult {
                        name: "Compositor",
                        status: CheckStatus::Fail,
                        detail: format!("{kind} detected, but backend probe failed: {e}"),
                        fix: Some(compositor_fix_hint(kind)),
                    },
                    Err(_) => CheckResult {
                        name: "Compositor",
                        status: CheckStatus::Fail,
                        detail: format!(
                            "{kind} detected, but backend probe timed out after {}s",
                            COMPOSITOR_TIMEOUT.as_secs()
                        ),
                        fix: Some(compositor_fix_hint(kind)),
                    },
                }
            }
            Err(e) => CheckResult {
                name: "Compositor",
                status: CheckStatus::Fail,
                detail: format!("{kind} backend init failed: {e}"),
                fix: Some(compositor_fix_hint(kind)),
            },
        },
        CompositorKind::WaylandOther(_) => CheckResult {
            name: "Compositor",
            status: CheckStatus::Warn,
            detail: format!(
                "{kind} detected (no built-in adapter yet; supported: Hyprland, Sway, Ferron, GNOME/KDE portal, X11)"
            ),
            fix: Some(
                "See CONTRIBUTING.md to add a CompositorBackend adapter in ~60 lines.".to_string(),
            ),
        },
        CompositorKind::Unknown => CheckResult {
            name: "Compositor",
            status: CheckStatus::Fail,
            detail: "No Wayland or X11 display session detected".to_string(),
            fix: Some(
                "Run inside a graphical session with `WAYLAND_DISPLAY` or `DISPLAY` set."
                    .to_string(),
            ),
        },
    }
}

pub(crate) fn check_uinput() -> CheckResult {
    let path = Path::new("/dev/uinput");
    if !path.exists() {
        return CheckResult {
            name: "Virtual input (/dev/uinput)",
            status: CheckStatus::Fail,
            detail: "/dev/uinput does not exist".to_string(),
            fix: Some(
                "Load the kernel module: `sudo modprobe uinput` (add `uinput` to `/etc/modules-load.d/uinput.conf` to persist)."
                    .to_string(),
            ),
        };
    }

    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => CheckResult {
            name: "Virtual input (/dev/uinput)",
            status: CheckStatus::Ok,
            detail: "/dev/uinput is readable & writable (zero-sudo virtual input ready)".to_string(),
            fix: None,
        },
        Err(err) => CheckResult {
            name: "Virtual input (/dev/uinput)",
            status: CheckStatus::Fail,
            detail: format!("Cannot open /dev/uinput read/write: {err}"),
            fix: Some(
                "Add a udev rule granting your active desktop session uaccess to /dev/uinput (no `input` group required):\n\
                 echo 'KERNEL==\"uinput\", SUBSYSTEM==\"misc\", TAG+=\"uaccess\", OPTIONS+=\"static_node=uinput\"' | sudo tee /etc/udev/rules.d/70-linux-desktop-mcp.rules\n\
                 sudo udevadm control --reload-rules && sudo udevadm trigger /dev/uinput"
                    .to_string(),
            ),
        },
    }
}

async fn check_a11y_status(session: &zbus::Connection) -> CheckResult {
    let name = "Accessibility flag (org.a11y.Status IsEnabled)";
    match tokio::time::timeout(DBUS_TIMEOUT, crate::a11y::read_a11y_status_enabled(session)).await {
        Ok(Some(true)) => CheckResult {
            name,
            status: CheckStatus::Ok,
            detail: "IsEnabled = true".to_string(),
            fix: None,
        },
        Ok(Some(false)) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: "IsEnabled = false (linux-desktop-mcp sets it to true on first connect)"
                .to_string(),
            fix: Some(
                "Chromium/Electron may need `--force-renderer-accessibility` (or ACCESSIBILITY_ENABLED=1); Qt needs QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1; Firefox started without focus needs GNOME_ACCESSIBILITY=1."
                    .to_string(),
            ),
        },
        Ok(None) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: "could not read org.a11y.Status IsEnabled".to_string(),
            fix: None,
        },
        Err(_) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: format!(
                "timed out reading org.a11y.Status IsEnabled after {}s",
                DBUS_TIMEOUT.as_secs()
            ),
            fix: None,
        },
    }
}

async fn check_at_spi2(session: &zbus::Connection) -> CheckResult {
    let address_reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        session.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        ),
    )
    .await;

    let a11y_address: String = match address_reply {
        Ok(Ok(msg)) => match msg.body().deserialize() {
            Ok(addr) => addr,
            Err(err) => {
                return CheckResult {
                    name: "AT-SPI2 Accessibility Bus",
                    status: CheckStatus::Fail,
                    detail: format!("Invalid reply from org.a11y.Bus.GetAddress: {err}"),
                    fix: None,
                };
            }
        },
        Ok(Err(err)) => {
            return CheckResult {
                name: "AT-SPI2 Accessibility Bus",
                status: CheckStatus::Fail,
                detail: format!("org.a11y.Bus unreachable: {err}"),
                fix: Some(
                    "Install and start `at-spi2-core` (`at-spi-bus-launcher` / `at-spi2-registryd`), and enable desktop accessibility:\n\
                     gsettings set org.gnome.desktop.interface toolkit-accessibility true"
                        .to_string(),
                ),
            };
        }
        Err(_) => {
            return CheckResult {
                name: "AT-SPI2 Accessibility Bus",
                status: CheckStatus::Fail,
                detail: format!(
                    "Timed out calling org.a11y.Bus.GetAddress after {}s",
                    DBUS_TIMEOUT.as_secs()
                ),
                fix: Some("Check `systemctl --user status at-spi-dbus-bus.service`.".to_string()),
            };
        }
    };

    if a11y_address.trim().is_empty() {
        return CheckResult {
            name: "AT-SPI2 Accessibility Bus",
            status: CheckStatus::Fail,
            detail: "org.a11y.Bus returned an empty address".to_string(),
            fix: Some("Restart `at-spi-dbus-bus.service` (`systemctl --user restart at-spi-dbus-bus.service`).".to_string()),
        };
    }

    let a11y_conn = match zbus::connection::Builder::address(a11y_address.as_str()) {
        Ok(builder) => match tokio::time::timeout(DBUS_TIMEOUT, builder.build()).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                return CheckResult {
                    name: "AT-SPI2 Accessibility Bus",
                    status: CheckStatus::Fail,
                    detail: format!("Failed to connect to AT-SPI2 bus `{a11y_address}`: {err}"),
                    fix: Some(
                        "Check `systemctl --user status at-spi-dbus-bus.service`.".to_string(),
                    ),
                };
            }
            Err(_) => {
                return CheckResult {
                    name: "AT-SPI2 Accessibility Bus",
                    status: CheckStatus::Fail,
                    detail: format!(
                        "Timed out connecting to AT-SPI2 bus `{a11y_address}` after {}s",
                        DBUS_TIMEOUT.as_secs()
                    ),
                    fix: Some(
                        "Check `systemctl --user status at-spi-dbus-bus.service`.".to_string(),
                    ),
                };
            }
        },
        Err(err) => {
            return CheckResult {
                name: "AT-SPI2 Accessibility Bus",
                status: CheckStatus::Fail,
                detail: format!("Malformed AT-SPI2 bus address `{a11y_address}`: {err}"),
                fix: None,
            };
        }
    };

    // Ask the registry first so D-Bus can activate it on demand (e.g. on Ferron).
    let child_count = query_a11y_root_child_count(&a11y_conn).await;
    let registry_present: bool = child_count.is_some()
        || match tokio::time::timeout(
            DBUS_TIMEOUT,
            a11y_conn.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &("org.a11y.atspi.Registry",),
            ),
        )
        .await
        {
            Ok(Ok(reply)) => reply.body().deserialize().unwrap_or(false),
            _ => false,
        };

    if !registry_present {
        return CheckResult {
            name: "AT-SPI2 Accessibility Bus",
            status: CheckStatus::Fail,
            detail: format!(
                "Connected to `{a11y_address}`, but `org.a11y.atspi.Registry` is not running"
            ),
            fix: Some(
                "Ensure `at-spi2-registryd` is installed and running in your session.".to_string(),
            ),
        };
    }

    let detail = match child_count {
        Some(n) => format!(
            "Connected (`{a11y_address}`, `org.a11y.atspi.Registry` active, {n} registered app(s))"
        ),
        None => format!("Connected (`{a11y_address}`, `org.a11y.atspi.Registry` active)"),
    };

    CheckResult {
        name: "AT-SPI2 Accessibility Bus",
        status: CheckStatus::Ok,
        detail,
        fix: None,
    }
}

async fn query_a11y_root_child_count(conn: &zbus::Connection) -> Option<i32> {
    let reply = tokio::time::timeout(
        DBUS_TIMEOUT,
        conn.call_method(
            Some("org.a11y.atspi.Registry"),
            "/org/a11y/atspi/accessible/root",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "ChildCount"),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let val: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    i32::try_from(val).ok()
}

async fn check_gnome_extension() -> CheckResult {
    use crate::backends::gnome::{EXTENSION_API, EXTENSION_UUID, GnomeBackend};
    let (status, detail) = match GnomeBackend::new().extension_version().await {
        Ok(Some(EXTENSION_API)) => (CheckStatus::Ok, format!("{EXTENSION_UUID} active")),
        Ok(Some(v)) => (
            CheckStatus::Warn,
            format!(
                "{EXTENSION_UUID} running has API version {v}, this binary expects {EXTENSION_API}"
            ),
        ),
        Ok(None) => (CheckStatus::Warn, format!("{EXTENSION_UUID} is not active")),
        Err(err) => (CheckStatus::Warn, format!("{err:#}")),
    };
    CheckResult {
        name: "GNOME Shell extension",
        status,
        detail,
        fix: (status != CheckStatus::Ok).then(|| {
            "Run `linux-desktop-mcp setup`, then log out and back in (GNOME loads new extensions only at login)."
                .to_string()
        }),
    }
}

async fn check_kde_features(session_res: &Result<zbus::Connection, String>) -> Vec<CheckResult> {
    let mut out = Vec::new();
    let desktop_auth = crate::backends::kde::desktop_file_authorized();

    match session_res {
        Ok(conn) => {
            let (ss2, kga, a11y_on) = tokio::join!(
                crate::backends::kde::probe_screenshot2_status(conn),
                crate::backends::kde::probe_kglobalaccel_status(conn),
                tokio::time::timeout(DBUS_TIMEOUT, crate::a11y::read_a11y_status_enabled(conn)),
            );

            let ss2_check = match ss2 {
                crate::backends::kde::ScreenShot2Status::Available => {
                    let note = match &desktop_auth {
                        Some(p) => format!("silent capture ready (authorized by {})", p.display()),
                        None => "silent capture ready (no .desktop restriction enforced by this KWin)"
                            .to_string(),
                    };
                    CheckResult {
                        name: "KWin ScreenShot2",
                        status: CheckStatus::Ok,
                        detail: note,
                        fix: None,
                    }
                }
                crate::backends::kde::ScreenShot2Status::NotAuthorized(msg) => CheckResult {
                    name: "KWin ScreenShot2",
                    status: CheckStatus::Warn,
                    detail: format!("not authorized ({msg}); falling back to xdg-desktop-portal"),
                    fix: Some(
                        "Install linux-desktop-mcp.desktop (with `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2`) into `/usr/share/applications/` or `~/.local/share/applications/` (the AUR package installs it automatically)."
                            .to_string(),
                    ),
                },
                crate::backends::kde::ScreenShot2Status::Unavailable(msg) => CheckResult {
                    name: "KWin ScreenShot2",
                    status: CheckStatus::Warn,
                    detail: format!("unavailable ({msg}); falling back to xdg-desktop-portal"),
                    fix: Some(
                        "Ensure KWin's screenshot plugin is enabled and `xdg-desktop-portal-kde` is running."
                            .to_string(),
                    ),
                },
                crate::backends::kde::ScreenShot2Status::Error(msg) => CheckResult {
                    name: "KWin ScreenShot2",
                    status: CheckStatus::Warn,
                    detail: format!("probe failed: {msg}"),
                    fix: None,
                },
            };
            out.push(ss2_check);

            let kga_check = match kga {
                Ok(n) => CheckResult {
                    name: "KGlobalAccel shortcuts",
                    status: CheckStatus::Ok,
                    detail: format!(
                        "{n} active global shortcut(s) loaded for handover confinement"
                    ),
                    fix: None,
                },
                Err(err) => CheckResult {
                    name: "KGlobalAccel shortcuts",
                    status: CheckStatus::Warn,
                    detail: format!(
                        "could not read live shortcuts ({err:#}); handover key checks will fail closed"
                    ),
                    fix: Some(
                        "Ensure `org.kde.kglobalaccel` is reachable on the session D-Bus."
                            .to_string(),
                    ),
                },
            };
            out.push(kga_check);

            let qt_env = env::var("QT_LINUX_ACCESSIBILITY_ALWAYS_ON").is_ok_and(|v| v == "1");
            let dbus_on = matches!(a11y_on, Ok(Some(true)));
            out.push(CheckResult {
                name: "Qt accessibility (KDE)",
                status: if qt_env || dbus_on {
                    CheckStatus::Ok
                } else {
                    CheckStatus::Warn
                },
                detail: if qt_env {
                    "QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1 is set".to_string()
                } else if dbus_on {
                    "org.a11y.Status.IsEnabled=true (Qt6/Plasma apps expose trees)".to_string()
                } else {
                    "QT_LINUX_ACCESSIBILITY_ALWAYS_ON is not set and org.a11y.Status.IsEnabled is not true".to_string()
                },
                fix: if qt_env || dbus_on {
                    None
                } else {
                    Some("Set `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1` in your session environment for Qt5/Qt6 apps.".to_string())
                },
            });
        }
        Err(err) => {
            out.push(CheckResult {
                name: "KWin ScreenShot2",
                status: CheckStatus::Warn,
                detail: format!("session D-Bus unavailable: {err}"),
                fix: None,
            });
            out.push(CheckResult {
                name: "KGlobalAccel shortcuts",
                status: CheckStatus::Warn,
                detail: format!("session D-Bus unavailable: {err}"),
                fix: None,
            });
        }
    }

    out
}

fn check_tool(name: &'static str, binary: &str, required: bool, fix_hint: &str) -> CheckResult {
    match find_in_path(binary) {
        Some(path) => CheckResult {
            name,
            status: CheckStatus::Ok,
            detail: format!("Found at {}", path.display()),
            fix: None,
        },
        None => CheckResult {
            name,
            status: if required {
                CheckStatus::Fail
            } else {
                CheckStatus::Warn
            },
            detail: format!("`{binary}` not found in PATH"),
            fix: Some(fix_hint.to_string()),
        },
    }
}

fn check_any_tool(
    name: &'static str,
    binaries: &[&str],
    required: bool,
    fix_hint: &str,
) -> CheckResult {
    for &binary in binaries {
        if let Some(path) = find_in_path(binary) {
            return CheckResult {
                name,
                status: CheckStatus::Ok,
                detail: format!("Found `{binary}` at {}", path.display()),
                fix: None,
            };
        }
    }
    CheckResult {
        name,
        status: if required {
            CheckStatus::Fail
        } else {
            CheckStatus::Warn
        },
        detail: format!("none of `{}` found in PATH", binaries.join("`, `")),
        fix: Some(fix_hint.to_string()),
    }
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compositor_aware_tool_checks_match_session_type() {
        let hypr_names: Vec<_> = tool_checks_for_compositor(&CompositorKind::Hyprland)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(
            hypr_names,
            vec!["Screen capture (grim)", "Clipboard helper (wl-copy)"]
        );

        let gnome_names: Vec<_> = tool_checks_for_compositor(&CompositorKind::Gnome)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(gnome_names, vec!["Clipboard helper (wl-copy)"]);

        let x11_names: Vec<_> = tool_checks_for_compositor(&CompositorKind::X11)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(
            x11_names,
            vec![
                "X11 window list (wmctrl)",
                "X11 window control (xdotool)",
                "Screen capture (import / scrot)",
                "Clipboard helper (xclip)",
            ]
        );
    }

    #[test]
    fn parses_desktop_protocol_from_initialize_reply() {
        assert_eq!(
            parse_handshake_protocol(r#"{"jsonrpc":"2.0","id":1,"result":{"desktopProtocol":1}}"#),
            Some(1)
        );
        assert_eq!(
            parse_handshake_protocol(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
            None
        );
        assert_eq!(parse_handshake_protocol("not json"), None);
    }

    #[test]
    fn executable_check_requires_exec_bit() {
        let path = std::env::temp_dir().join(format!("ldm-exec-test-{}", std::process::id()));
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&path));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&path));

        let _ = std::fs::remove_file(&path);
    }
}
