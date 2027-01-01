//! `linux-desktop-mcp setup`: install and enable the systemd user unit that runs
//! `serve --socket`, so local clients (`saathi`, CLI scripts) find a warm daemon.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::backends::{CompositorKind, detect_compositor};
use crate::doctor::{CheckStatus, check_uinput};

pub const UNIT_NAME: &str = "linux-desktop-mcp.service";

/// Quote one `ExecStart=` word the way systemd expects (double quotes, `\` and `"` escaped,
/// `%` doubled so specifiers aren't expanded).
fn systemd_quote(word: &str) -> String {
    let mut out = String::from("\"");
    for c in word.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Contents of the user unit for the binary at `exe`, with `serve_args` appended to
/// `serve --socket` (each quoted for systemd).
pub fn unit_file(exe: &Path, serve_args: &[String]) -> String {
    let extra: String = serve_args
        .iter()
        .map(|a| format!(" {}", systemd_quote(a)))
        .collect();
    format!(
        "[Unit]\n\
         Description=linux-desktop-mcp daemon (local socket for saathi and CLI clients)\n\
         Documentation=https://github.com/Mayaskara25/linux-computer-use-mcp\n\
         After=graphical-session.target\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} serve --socket{}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        systemd_quote(&exe.to_string_lossy()),
        extra
    )
}

/// `<config_home>/systemd/user/linux-desktop-mcp.service`, where `config_home` is
/// `$XDG_CONFIG_HOME` (if absolute) else `$HOME/.config`.
pub fn unit_path_in(xdg_config_home: Option<&Path>, home: Option<&Path>) -> Result<PathBuf> {
    let base = match xdg_config_home.filter(|p| p.is_absolute()) {
        Some(p) => p.to_path_buf(),
        None => home
            .context("neither XDG_CONFIG_HOME nor HOME is set")?
            .join(".config"),
    };
    Ok(base.join("systemd/user").join(UNIT_NAME))
}

fn unit_path_from_env() -> Result<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    unit_path_in(xdg.as_deref(), home.as_deref())
}

/// Write `content` to `path` (creating parent directories), mode 0644.
pub fn write_unit(path: &Path, content: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().context("unit path has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Options of `linux-desktop-mcp setup`.
#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    /// Only print the unit to stdout; write nothing.
    pub print: bool,
    /// Write the unit but do not call `systemctl`.
    pub no_enable: bool,
    /// Run the daemon with `--read-only`.
    pub read_only: bool,
    /// Run the daemon with `--allow-workspace <name>` for each entry.
    pub allow_workspaces: Vec<String>,
}

impl SetupOptions {
    /// Extra `serve` arguments for the unit's `ExecStart=`.
    pub fn serve_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.read_only {
            args.push("--read-only".to_string());
        }
        for ws in &self.allow_workspaces {
            args.push("--allow-workspace".to_string());
            args.push(ws.clone());
        }
        args
    }
}

/// Desktop entry that lets the binary at `exe` take silent screenshots on KWin releases that check
/// `X-KDE-DBUS-Restricted-Interfaces` (KWin matches `Exec=` against the caller's executable).
pub fn kde_desktop_entry(exe: &Path) -> String {
    // Desktop Entry spec: a quoted argument escapes `"`, `` ` ``, `$` and `\\`, and the string value
    // escapes each backslash again; a literal `%` is `%%`.
    let mut quoted = String::new();
    for c in exe.to_string_lossy().chars() {
        match c {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(c);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            c if c.is_control() => {}
            c => quoted.push(c),
        }
    }
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=linux-desktop-mcp\n\
         Comment=Native Computer-Use MCP server for Linux and Wayland\n\
         Exec=\"{quoted}\"\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"
    )
}

/// Where the per-user desktop entry goes.
fn kde_desktop_entry_path(xdg_data_home: Option<&Path>, home: Option<&Path>) -> Result<PathBuf> {
    Ok(user_data_dir(xdg_data_home, home)?.join("applications/linux-desktop-mcp.desktop"))
}

fn user_data_dir(xdg_data_home: Option<&Path>, home: Option<&Path>) -> Result<PathBuf> {
    Ok(match (xdg_data_home.filter(|p| p.is_absolute()), home) {
        (Some(x), _) => x.to_path_buf(),
        (None, Some(h)) if h.is_absolute() => h.join(".local/share"),
        _ => bail!("neither XDG_DATA_HOME nor HOME is set to an absolute path"),
    })
}

/// Plasma only: write the desktop entry (never over an existing one) and say how to bind the
/// panic-stop and take-back commands, which Plasma has no config file line for.
fn setup_kde(exe: &Path, entry: &Path, out: &mut dyn FnMut(&str)) -> Result<()> {
    if entry.exists() {
        out(&format!("Kept existing {}", entry.display()));
    } else {
        write_unit(entry, &kde_desktop_entry(exe))?;
        out(&format!(
            "Wrote {} (silent screenshots on KWin)",
            entry.display()
        ));
    }
    out(
        "Bind the safety keys in System Settings > Keyboard > Shortcuts > Add New > Command or Script: \
         `linux-desktop-mcp stop` (panic stop, e.g. Meta+Shift+Esc) and `linux-desktop-mcp takeback` (e.g. Meta+Shift+H).",
    );
    Ok(())
}

const EXTENSION_FILES: [(&str, &str); 2] = [
    (
        "metadata.json",
        include_str!("../extension/gnome/metadata.json"),
    ),
    (
        "extension.js",
        include_str!("../extension/gnome/extension.js"),
    ),
];

/// Write the GNOME Shell extension below `data_home`. Returns whether anything changed.
fn write_gnome_extension(data_home: &Path) -> Result<bool> {
    let dir = data_home
        .join("gnome-shell/extensions")
        .join(crate::backends::gnome::EXTENSION_UUID);
    let mut changed = false;
    for (name, content) in EXTENSION_FILES {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|old| old == content) {
            continue;
        }
        write_unit(&path, content)?;
        changed = true;
    }
    Ok(changed)
}

/// `gsettings` string list with `uuid` added, or `None` when it is already there. Refuses text it
/// doesn't recognize, so the user's list is never replaced by a broken one.
fn with_extension(list: &str, uuid: &str) -> Result<Option<String>> {
    let list = list.trim();
    if list == "@as []" || list == "[]" {
        return Ok(Some(format!("['{uuid}']")));
    }
    let Some(inner) = list.strip_prefix('[').and_then(|l| l.strip_suffix(']')) else {
        bail!("unexpected value of enabled-extensions: {list}");
    };
    if inner.contains(&format!("'{uuid}'")) {
        return Ok(None);
    }
    Ok(Some(format!("[{inner}, '{uuid}']")))
}

fn gsettings(args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("gsettings")
        .args(args)
        .output()
        .context("failed to run `gsettings`")?;
    if !out.status.success() {
        bail!(
            "gsettings {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// GNOME only: install the Shell extension for this user and turn it on.
fn setup_gnome(data_home: &Path) -> Result<()> {
    let uuid = crate::backends::gnome::EXTENSION_UUID;
    let changed = write_gnome_extension(data_home)?;
    let enabled = gsettings(&["get", "org.gnome.shell", "enabled-extensions"])?;
    let added = with_extension(&enabled, uuid)?;
    if let Some(list) = &added {
        gsettings(&["set", "org.gnome.shell", "enabled-extensions", list])?;
    }
    if changed || added.is_some() {
        println!(
            "Installed the GNOME Shell extension {uuid}. Log out and back in: GNOME loads it only at login."
        );
    } else {
        println!("The GNOME Shell extension {uuid} is already installed.");
    }
    println!(
        "Super+Shift+Backspace is the panic stop once an agent has started working. For a key that hands the screen back, add \
         `linux-desktop-mcp takeback` (e.g. Super+Shift+H) in Settings > Keyboard > View and Customize Shortcuts > Custom Shortcuts."
    );
    Ok(())
}

/// Run `setup`. `systemctl` runs `systemctl --user <args…>` (injected so tests never call it).
/// Returns `Ok(true)` when everything succeeded and the uinput check passed.
pub fn run_setup_with(
    opts: SetupOptions,
    exe: &Path,
    unit_path: &Path,
    systemctl: &dyn Fn(&[&str]) -> Result<()>,
    out: &mut dyn FnMut(&str),
) -> Result<bool> {
    let unit = unit_file(exe, &opts.serve_args());
    if opts.print {
        out(unit.trim_end());
        return Ok(true);
    }
    write_unit(unit_path, &unit)?;
    out(&format!("Wrote {}", unit_path.display()));

    let mut ok = true;
    let uinput = check_uinput();
    let badge = match uinput.status {
        CheckStatus::Ok => "[OK]  ",
        CheckStatus::Warn => "[WARN]",
        CheckStatus::Fail => {
            ok = false;
            "[FAIL]"
        }
    };
    out(&format!("{badge} {}: {}", uinput.name, uinput.detail));
    if let Some(fix) = &uinput.fix {
        for line in fix.lines() {
            out(&format!("       -> {line}"));
        }
    }

    if opts.no_enable {
        out(&format!(
            "Not enabling (--no-enable). Run: systemctl --user daemon-reload && systemctl --user enable --now {UNIT_NAME}"
        ));
        return Ok(ok);
    }
    systemctl(&["daemon-reload"]).context("systemctl --user daemon-reload failed")?;
    systemctl(&["enable", "--now", UNIT_NAME])
        .with_context(|| format!("systemctl --user enable --now {UNIT_NAME} failed"))?;
    out(&format!("Enabled and started {UNIT_NAME}."));
    out(
        "The daemon needs your compositor's environment (WAYLAND_DISPLAY, XDG_CURRENT_DESKTOP, NIRI_SOCKET, HYPRLAND_INSTANCE_SIGNATURE, \
         DBUS_SESSION_BUS_ADDRESS). If it fails to start, import it from your compositor config, e.g. \
         `dbus-update-activation-environment --systemd --all`, and make sure graphical-session.target is reached.",
    );
    out("Check it with: linux-desktop-mcp doctor");
    Ok(ok)
}

fn real_systemctl(args: &[&str]) -> Result<()> {
    let status = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .context("failed to run `systemctl` (is systemd available?)")?;
    if !status.success() {
        bail!("exited with {status}");
    }
    Ok(())
}

/// CLI entry point for `linux-desktop-mcp setup`.
pub fn run_setup(opts: SetupOptions) -> Result<bool> {
    let exe = std::env::current_exe().context("cannot determine the current executable path")?;
    let unit_path = if opts.print {
        PathBuf::new()
    } else {
        unit_path_from_env()?
    };
    if !opts.print && detect_compositor() == CompositorKind::Kde {
        let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let done = kde_desktop_entry_path(var("XDG_DATA_HOME").as_deref(), var("HOME").as_deref())
            .and_then(|entry| setup_kde(&exe, &entry, &mut |l| println!("{l}")));
        // Screenshots still work through the portal: the daemon is worth installing regardless.
        if let Err(err) = done {
            println!("[WARN] KDE desktop entry: {err:#}");
        }
    }
    if !opts.print && detect_compositor() == CompositorKind::Gnome {
        let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let done = user_data_dir(var("XDG_DATA_HOME").as_deref(), var("HOME").as_deref())
            .and_then(|dir| setup_gnome(&dir));
        // Screenshots and background input work without it: the daemon is worth installing regardless.
        if let Err(err) = done {
            println!("[WARN] GNOME Shell extension: {err:#}");
        }
    }
    run_setup_with(opts, &exe, &unit_path, &real_systemctl, &mut |l| {
        println!("{l}");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ldm-setup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn unit_file_runs_serve_socket_with_the_given_binary() {
        let u = unit_file(Path::new("/home/me/.cargo/bin/linux-desktop-mcp"), &[]);
        assert!(u.contains("ExecStart=\"/home/me/.cargo/bin/linux-desktop-mcp\" serve --socket\n"));
        assert!(u.contains("[Install]\nWantedBy=graphical-session.target"));
        assert!(u.contains("Restart=on-failure"));
        // Odd paths are quoted/escaped, never split into extra words or specifiers.
        let u = unit_file(Path::new("/opt/my apps/100%/ldm\"x"), &[]);
        assert!(u.contains("ExecStart=\"/opt/my apps/100%%/ldm\\\"x\" serve --socket"));
    }

    #[test]
    fn gnome_extension_is_written_once_and_the_enabled_list_only_grows() {
        let dir = tmp("gnome");
        assert!(write_gnome_extension(&dir).unwrap());
        assert!(!write_gnome_extension(&dir).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        let uuid = crate::backends::gnome::EXTENSION_UUID;
        assert!(EXTENSION_FILES[0].1.contains(uuid));
        assert!(EXTENSION_FILES[1].1.contains(&format!(
            "API_VERSION = {};",
            crate::backends::gnome::EXTENSION_API
        )));
        let one = with_extension("@as []\n", uuid).unwrap().unwrap();
        assert_eq!(one, format!("['{uuid}']"));
        assert_eq!(with_extension(&one, uuid).unwrap(), None);
        assert_eq!(
            with_extension("['a@b', 'c@d']", uuid).unwrap().unwrap(),
            format!("['a@b', 'c@d', '{uuid}']")
        );
        assert!(with_extension("garbage", uuid).is_err());
    }

    #[test]
    fn kde_entry_authorizes_this_binary_and_never_replaces_an_existing_one() {
        let e = kde_desktop_entry(Path::new("/home/me/.cargo/bin/linux-desktop-mcp"));
        assert!(e.contains("Exec=\"/home/me/.cargo/bin/linux-desktop-mcp\"\n"));
        assert!(e.contains("X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"));
        assert!(kde_desktop_entry(Path::new("/a%b")).contains("Exec=\"/a%%b\""));
        let dir = tmp("kde");
        let path = kde_desktop_entry_path(Some(&dir), None).unwrap();
        let mut lines = Vec::new();
        setup_kde(Path::new("/bin/ldm"), &path, &mut |l| {
            lines.push(l.to_string())
        })
        .unwrap();
        assert!(lines[0].starts_with("Wrote ") && lines[1].contains("takeback"));
        std::fs::write(&path, "mine").unwrap();
        setup_kde(Path::new("/bin/ldm"), &path, &mut |_| {}).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
        assert!(kde_desktop_entry_path(None, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unit_path_prefers_xdg_config_home_then_home() {
        let p = unit_path_in(Some(Path::new("/cfg")), Some(Path::new("/home/u"))).unwrap();
        assert_eq!(p, Path::new("/cfg/systemd/user/linux-desktop-mcp.service"));
        let p = unit_path_in(None, Some(Path::new("/home/u"))).unwrap();
        assert_eq!(
            p,
            Path::new("/home/u/.config/systemd/user/linux-desktop-mcp.service")
        );
        // A relative XDG_CONFIG_HOME is ignored, per the XDG spec.
        let p = unit_path_in(Some(Path::new("rel")), Some(Path::new("/home/u"))).unwrap();
        assert!(p.starts_with("/home/u/.config"));
        assert!(unit_path_in(None, None).is_err());
    }

    #[test]
    fn setup_writes_unit_and_drives_systemctl_through_the_injected_runner() {
        let dir = tmp("write");
        let path = unit_path_in(Some(&dir), None).unwrap();
        let calls = RefCell::new(Vec::<String>::new());
        let mut lines = Vec::<String>::new();
        let runner = |args: &[&str]| -> Result<()> {
            calls.borrow_mut().push(args.join(" "));
            Ok(())
        };
        run_setup_with(
            SetupOptions::default(),
            Path::new("/bin/ldm"),
            &path,
            &runner,
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            unit_file(Path::new("/bin/ldm"), &[])
        );
        assert_eq!(
            *calls.borrow(),
            vec![
                "daemon-reload".to_string(),
                format!("enable --now {UNIT_NAME}")
            ]
        );
        assert!(lines.iter().any(|l| l.starts_with("Wrote ")));

        // --no-enable writes but never calls systemctl.
        let dir2 = tmp("noenable");
        let path2 = unit_path_in(Some(&dir2), None).unwrap();
        let never = |_: &[&str]| -> Result<()> { panic!("systemctl must not run") };
        run_setup_with(
            SetupOptions {
                print: false,
                no_enable: true,
                ..Default::default()
            },
            Path::new("/bin/ldm"),
            &path2,
            &never,
            &mut |_| {},
        )
        .unwrap();
        assert!(path2.exists());

        // --print only prints the unit: no file, no systemctl.
        let dir3 = tmp("print");
        let path3 = unit_path_in(Some(&dir3), None).unwrap();
        let mut printed = Vec::<String>::new();
        run_setup_with(
            SetupOptions {
                print: true,
                no_enable: false,
                ..Default::default()
            },
            Path::new("/bin/ldm"),
            &path3,
            &never,
            &mut |l| printed.push(l.to_string()),
        )
        .unwrap();
        assert!(!path3.exists());
        assert_eq!(
            printed.join("\n") + "\n",
            unit_file(Path::new("/bin/ldm"), &[])
        );

        // A failing systemctl surfaces as an error.
        let dir4 = tmp("fail");
        let path4 = unit_path_in(Some(&dir4), None).unwrap();
        let failing = |_: &[&str]| -> Result<()> { bail!("boom") };
        let err = run_setup_with(
            SetupOptions::default(),
            Path::new("/bin/ldm"),
            &path4,
            &failing,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("daemon-reload"));
        for d in [dir, dir2, dir3, dir4] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn setup_passes_read_only_and_allowed_workspaces_to_the_unit() {
        let opts = SetupOptions {
            read_only: true,
            allow_workspaces: vec!["9".into(), "my ws".into()],
            ..Default::default()
        };
        let u = unit_file(Path::new("/bin/ldm"), &opts.serve_args());
        assert!(
            u.contains(
                "ExecStart=\"/bin/ldm\" serve --socket \"--read-only\" \"--allow-workspace\" \"9\" \"--allow-workspace\" \"my ws\"\n"
            ),
            "{u}"
        );
        assert!(SetupOptions::default().serve_args().is_empty());
    }
}
