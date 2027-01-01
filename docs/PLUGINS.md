# One Linux installation, three clients

Run these commands on the Linux desktop you want to control. Grant access only to trusted clients. A writable server can read windows and send real input. For inspection only, configure the client manually with `linux-desktop-mcp serve --read-only` or use a read-only daemon below.

## Install the executable once

```sh
git clone --branch v0.7.0 https://github.com/Mayaskara25/linux-computer-use-mcp.git
cd linux-computer-use-mcp
./scripts/install.sh
export PATH="$HOME/.local/bin:$PATH"
linux-desktop-mcp --version
linux-desktop-mcp doctor
```

The installer reuses 0.7.0 on PATH or downloads the Linux x86-64 GitHub release, checks its accompanying SHA-256 and installs it in ~/.local/bin. The checksum detects corruption and relies on GitHub release integrity. For other architectures build with `cargo build --release --locked` and run `./scripts/install.sh --from target/release/linux-desktop-mcp`. Only use trusted local binaries. To keep an existing Cargo installation path set `LDM_BIN_DIR="$HOME/.cargo/bin"` before the installer command. It backs up replaced binaries.

Ensure the client itself inherits that PATH, including when launched from a desktop menu. See [setup](SETUP.md) for input permissions, Ferron environment variables and the GNOME Shell extension. Installing the plugin does not grant OS permissions or enable the service.

## Register each client you use

Avoid duplicate registrations. If you already have a manual MCP entry with custom restrictions, keep it and use `linux-desktop-mcp skill --install` instead. The packaged plugin runs `linux-desktop-mcp plugin`, equivalent to unrestricted `serve` by default. Terminal and DevTools channels require explicit configuration.

**Claude Code**

```sh
claude plugin marketplace add Mayaskara25/linux-computer-use-mcp
claude plugin install linux-desktop@linux-desktop-tools
```

**Codex**

```sh
codex plugin marketplace add Mayaskara25/linux-computer-use-mcp
codex plugin add linux-desktop@linux-desktop-tools
```

**Antigravity**, from the checkout above

```sh
agy plugin validate ./plugins/linux-desktop
agy plugin install "$PWD/plugins/linux-desktop"
```

Restart the client, check its MCP tools and try listing windows. Each plugin includes the same skill. An install in one client does not register the others. Removing a plugin leaves the shared executable and other clients intact. To update, run the new release's installer, refresh each marketplace or reinstall the plugin, and restart running servers. To remove the executable, first unregister all clients and stop any configured user service, then remove only the executable you installed.

## Share a daemon explicitly

By default each client starts an independent process. To share one server, run this on the desktop in a separate terminal for a read-only trial:

```sh
linux-desktop-mcp serve --socket --read-only
```

Use an unused socket or an existing daemon with known permissions. Set `LINUX_DESKTOP_MCP_SHARED=1` in each plugin client's environment before launch. For manual integrations set command to `linux-desktop-mcp` and arguments to `["bridge"]`. For a custom socket use `bridge --socket /absolute/path`. No connection falls back to a writable server. The bridge checks the peer UID and forwards stdio over one Unix connection per client. Session state is separate. The daemon controls allowed workspaces, read-only mode, terminal access, browser ports and Stop. Only share it among clients trusted with the same permissions. It cannot enforce different privileges per client.

## Maintainer checks

Edit skills under `skills/linux-desktop`. Run `python3 scripts/package-plugins.py` (Python 3.11+) and commit the generated package. Run `claude plugin validate plugins/linux-desktop`, `agy plugin validate plugins/linux-desktop` and `python3 tests/plugin_smoke.py target/debug/linux-desktop-mcp` on a desktop. For local marketplace tests use the absolute repository path instead of the GitHub slug. The smoke test installs in a temporary directory, checks the three launch definitions, and lists windows through concurrent read-only bridges. It never sends desktop input.
