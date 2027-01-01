"""Run on a Linux desktop with python3 tests/plugin_smoke.py PATH_TO_BINARY."""
import json
import os
from pathlib import Path
import signal
import subprocess as sp
import sys
import tempfile
import time
from contextlib import ExitStack

root = Path(__file__).resolve().parents[1]
binary = Path(sys.argv[1]).resolve()
plugin = root / "plugins/linux-desktop"
version = (plugin / "plugin.json").read_text()
version = json.loads(version)["version"]
configs = [".claude-plugin/plugin.json", "mcp.json", "mcp_config.json"]
signal.alarm(90)


def call(client, method, params, seq):
    msg = dict(jsonrpc="2.0", id=seq, method=method, params=params)
    client.stdin.write(json.dumps(msg) + "\n")
    client.stdin.flush()
    while line := client.stdout.readline():
        result = json.loads(line)
        if result.get("id") == seq:
            assert "error" not in result, result
            return result["result"]
    raise AssertionError("unexpected EOF")


def connect(stack, config, env):
    server = json.loads((plugin / config).read_text())["mcpServers"]["linux-desktop"]
    p = stack.enter_context(sp.Popen([server["command"], *server["args"]], env=env,
                                      stdin=sp.PIPE, stdout=sp.PIPE, text=True))
    stack.callback(p.kill)
    hello = call(p, "initialize", dict(protocolVersion="2025-06-18", capabilities={},
                 clientInfo=dict(name=config, version="1")), 1)
    assert hello["serverInfo"]["version"] == version, hello
    names = {t["name"] for t in call(p, "tools/list", {}, 2)["tools"]}
    assert {"desktop_fill", "desktop_window"} <= names
    assert not {"desktop_terminal", "desktop_tab"} & names
    return p


with tempfile.TemporaryDirectory() as temp, ExitStack() as stack:
    bindir = Path(temp) / "bin"
    env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}", LDM_BIN_DIR=str(bindir),
               LINUX_DESKTOP_MCP_SHARED="0", LINUX_DESKTOP_MCP_NO_OVERLAY="1")
    for key in ("LINUX_DESKTOP_MCP_TERMINALS", "LINUX_DESKTOP_MCP_DEVTOOLS_PORTS"):
        env.pop(key, None)
    install = root / "scripts/install.sh"
    sp.run([install, "--from", binary], env=env, check=True)
    sp.run([install], env=env, check=True)
    for config in configs:
        with ExitStack() as direct:
            client = connect(direct, config, env)
            client.stdin.close()
            assert client.wait(timeout=10) == 0
    # Only the bridges get the isolated runtime path. The daemon needs real Wayland.
    sock = Path(temp) / "linux-desktop-mcp.sock"
    shared = dict(env, XDG_RUNTIME_DIR=temp, LINUX_DESKTOP_MCP_SHARED="1")
    assert sp.run([binary, "plugin"], env=shared, input=b"", capture_output=True).returncode != 0
    daemon = stack.enter_context(sp.Popen([binary, "serve", "--socket", sock, "--read-only"], env=env))
    stack.callback(daemon.kill)
    for _ in range(200):
        if sock.exists():
            break
        time.sleep(.05)
    clients = [connect(stack, cfg, shared) for cfg in configs]
    for c in clients:
        reply = call(c, "tools/call", dict(name="desktop_list_windows", arguments={}), 3)
        assert not reply.get("isError"), reply
        c.stdin.close()
        assert c.wait(timeout=10) == 0
    assert daemon.poll() is None
    daemon.terminate()
    daemon.wait(timeout=10)
    print("PASS: installer reuse, three stdio clients, missing daemon, three simultaneous bridges")
