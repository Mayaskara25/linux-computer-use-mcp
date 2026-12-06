use std::env;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use crate::backends::{CompositorKind, detect_backend, detect_compositor};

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

/// Run all Phase 1 environment readiness checks and print a structured report.
/// Returns `true` if there are no `Fail` results.
pub async fn run_doctor() -> bool {
    let (compositor, at_spi2, a11y_status) =
        tokio::join!(check_compositor(), check_at_spi2(), check_a11y_status());
    let checks = vec![
        compositor,
        check_uinput(),
        at_spi2,
        a11y_status,
        check_overlay_support(),
        check_overlay_running(),
        check_stop_state(),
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
    ];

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

fn check_overlay_support() -> CheckResult {
    let name = "Overlay support (wlr-layer-shell)";
    if env::var_os("WAYLAND_DISPLAY").is_none() {
        return CheckResult {
            name,
            status: CheckStatus::Warn,
            detail:
                "no WAYLAND_DISPLAY; the border overlay falls back to notify-send notifications"
                    .to_string(),
            fix: None,
        };
    }
    match crate::overlay::layer_shell_available() {
        Ok(true) => CheckResult {
            name,
            status: CheckStatus::Ok,
            detail: "compositor advertises zwlr_layer_shell_v1 (screen border available)"
                .to_string(),
            fix: None,
        },
        Ok(false) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail:
                "compositor lacks zwlr_layer_shell_v1; falling back to notify-send notifications"
                    .to_string(),
            fix: Some(
                "Install `libnotify` (notify-send) so the fallback notifications work.".to_string(),
            ),
        },
        Err(err) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: format!("could not query Wayland globals: {err:#}"),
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

async fn check_compositor() -> CheckResult {
    let kind = detect_compositor();
    match &kind {
        CompositorKind::Hyprland => match detect_backend() {
            Ok(backend) => {
                let (size_res, win_res) =
                    tokio::join!(backend.screen_size(), backend.list_windows());
                match (size_res, win_res) {
                    (Ok((w, h)), Ok(windows)) => CheckResult {
                        name: "Compositor",
                        status: CheckStatus::Ok,
                        detail: format!(
                            "{kind} — IPC active ({w}x{h}, {} mapped window(s))",
                            windows.len()
                        ),
                        fix: None,
                    },
                    (Err(e), _) | (_, Err(e)) => CheckResult {
                        name: "Compositor",
                        status: CheckStatus::Fail,
                        detail: format!("{kind} detected, but IPC query failed: {e}"),
                        fix: Some(
                            "Ensure you are running inside an active Hyprland session (`HYPRLAND_INSTANCE_SIGNATURE` set) and `hyprctl` is on PATH."
                                .to_string(),
                        ),
                    },
                }
            }
            Err(e) => CheckResult {
                name: "Compositor",
                status: CheckStatus::Fail,
                detail: format!("{kind} backend init failed: {e}"),
                fix: None,
            },
        },
        CompositorKind::Sway
        | CompositorKind::Gnome
        | CompositorKind::Kde
        | CompositorKind::WaylandOther(_)
        | CompositorKind::X11 => CheckResult {
            name: "Compositor",
            status: CheckStatus::Warn,
            detail: format!("{kind} detected (v0.1 currently implements Hyprland; adapter planned in Phase 5)"),
            fix: Some(
                "See PLAN.md Phase 5 for wlroots, GNOME/KDE xdg-desktop-portal, and X11 backend support."
                    .to_string(),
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

fn check_uinput() -> CheckResult {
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
                "Add a udev rule and join the `input` group, then log out and back in:\n\
                 echo 'KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\", OPTIONS+=\"static_node=uinput\"' | sudo tee /etc/udev/rules.d/99-uinput.rules\n\
                 sudo udevadm control --reload-rules && sudo udevadm trigger\n\
                 sudo usermod -aG input $USER"
                    .to_string(),
            ),
        },
    }
}

async fn check_a11y_status() -> CheckResult {
    let name = "Accessibility flag (org.a11y.Status IsEnabled)";
    let Ok(session) = zbus::Connection::session().await else {
        return CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: "session D-Bus unavailable".to_string(),
            fix: None,
        };
    };
    match crate::a11y::read_a11y_status_enabled(&session).await {
        Some(true) => CheckResult {
            name,
            status: CheckStatus::Ok,
            detail: "IsEnabled = true".to_string(),
            fix: None,
        },
        Some(false) => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: "IsEnabled = false (linux-desktop-mcp sets it to true on first connect)"
                .to_string(),
            fix: Some(
                "Chromium/Electron may need `--force-renderer-accessibility` (or ACCESSIBILITY_ENABLED=1); Qt needs QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1."
                    .to_string(),
            ),
        },
        None => CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: "could not read org.a11y.Status IsEnabled".to_string(),
            fix: None,
        },
    }
}

async fn check_at_spi2() -> CheckResult {
    let session = match zbus::Connection::session().await {
        Ok(conn) => conn,
        Err(err) => {
            return CheckResult {
                name: "AT-SPI2 Accessibility Bus",
                status: CheckStatus::Fail,
                detail: format!("Cannot connect to session D-Bus: {err}"),
                fix: Some(
                    "Ensure `DBUS_SESSION_BUS_ADDRESS` is set in your desktop session.".to_string(),
                ),
            };
        }
    };

    let address_reply = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await;

    let a11y_address: String = match address_reply {
        Ok(msg) => match msg.body().deserialize() {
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
        Err(err) => {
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
        Ok(builder) => match builder.build().await {
            Ok(conn) => conn,
            Err(err) => {
                return CheckResult {
                    name: "AT-SPI2 Accessibility Bus",
                    status: CheckStatus::Fail,
                    detail: format!("Failed to connect to AT-SPI2 bus `{a11y_address}`: {err}"),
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

    let registry_present: bool = match a11y_conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &("org.a11y.atspi.Registry",),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize().unwrap_or(false),
        Err(_) => false,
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

    let child_count = query_a11y_root_child_count(&a11y_conn).await;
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
    let reply = conn
        .call_method(
            Some("org.a11y.atspi.Registry"),
            "/org/a11y/atspi/accessible/root",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "ChildCount"),
        )
        .await
        .ok()?;
    let val: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    i32::try_from(val).ok()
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

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
