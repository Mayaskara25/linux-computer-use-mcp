# Security policy

`linux-desktop-mcp` drives a real desktop: it reads the screen and accessibility trees, and sends keyboard and
mouse input through `/dev/uinput`. Security issues here can mean an agent or a local process doing things the
user didn't allow, so reports are very welcome.

## Supported versions

| Version | Supported |
|---|---|
| 0.2.x (latest) | ✅ security fixes |
| < 0.2 | ❌ please upgrade |

Fixes ship as a new patch release on crates.io and GitHub, and in the PKGBUILD.

## Reporting a vulnerability

**Please don't open a public issue.** Report privately through GitHub:
**[Report a vulnerability](https://github.com/Mayaskara25/linux-computer-use-mcp/security/advisories/new)**
(repo → Security → Advisories → Report a vulnerability).

Include the version (`linux-desktop-mcp --version`), your desktop/compositor, the steps to reproduce, and the
impact as you see it. A minimal proof of concept helps, but please don't include real personal data, tokens or
screenshots of private content.

This is a small project maintained in spare time. I aim to acknowledge reports within a week, and to agree a fix
and disclosure date with you. You'll be credited in the advisory unless you'd rather not be.

## What counts as a vulnerability

The security model: **whoever can talk to the server can control the desktop.** That means the MCP client
that started it over stdio, or a local process that can connect to the daemon socket
(`$XDG_RUNTIME_DIR/linux-desktop-mcp.sock`, mode `0600`). Granting an agent that control is the point of the tool.
The safety features below exist to keep that control **visible, bounded and stoppable**.

In scope, for example:

- **Bypassing a safety control:**
  - input getting through with `serve --read-only`,
  - acting on a window outside `--allow-workspace` / `LINUX_DESKTOP_MCP_ALLOW_WORKSPACES`,
  - input continuing after the panic stop (`linux-desktop-mcp stop`),
  - hiding or suppressing the screen-in-use border while input is being sent.
- **Access beyond the intended user:**
  - another local user (or a sandboxed app) reaching the daemon socket,
  - the shipped udev rule granting `/dev/uinput` to more than the user logged in at the seat,
  - activity/state files that are writable or readable by other users.
- **Injection:** crafted tool arguments (window selectors, keys, text, file paths) that run commands or
  compositor dispatches other than the one intended.
- **Data leaks** the user didn't ask for:
  - clipboard contents not restored after `desktop_type` with `use_clipboard`,
  - screenshots or snapshots written to world-readable locations,
  - sensitive values (e.g. password fields) exposed in snapshots when they shouldn't be.
- Crashes or hangs that leave a **key or mouse button stuck down**, or that a tool call can trigger to take down
  input for the session.

Out of scope:

- What an authorised agent chooses to do with the access it was given (that's the agent's and its operator's
  responsibility). Use `--read-only`, `--allow-workspace` and a separate user account to limit it; see the README.
- **Prompt injection through on-screen content** (a web page or document telling the agent what to do) is a
  real risk for any computer-use agent, but it's a property of the agent, not of this server. Reports showing how
  the server could *help* mitigate it are welcome as feature requests.
- Accessibility bugs in third-party apps or toolkits (report those to the app or toolkit).
- Issues that need root or the same user's full shell access to begin with.

## Hardening tips for users

- Run test agents with `--allow-workspace <n>` and keep your own work on other workspaces.
- Prefer `serve --read-only` for agents that only need to look.
- Use a separate user account for unattended or experimental agents.
- Know the panic stop: `linux-desktop-mcp stop` (bind it to a key) halts all input until `resume`.
- Lock your screen when stepping away: mutating input is automatically refused while the session is locked (via logind `LockedHint` or a running `hyprlock`/`swaylock`/`gtklock`/`waylock`), so keystrokes cannot land in the lock-screen password field.
- Don't add yourself to the `input` group for this tool; the shipped `uaccess` udev rule is narrower.
