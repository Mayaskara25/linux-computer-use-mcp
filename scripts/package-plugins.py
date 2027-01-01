#!/usr/bin/env python3
"""Generate the portable distribution and both marketplace entries."""
import json
import shutil
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
out = root / "plugins/linux-desktop"
version = tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"]
manifest = dict(name="linux-desktop", version=version,
                description="Operate Linux desktop apps with accessibility and screenshots. Requires linux-desktop-mcp on PATH.")
servers = {"linux-desktop": dict(type="stdio", command="linux-desktop-mcp", args=["plugin"])}
schema = "https://agent-plugins.org/schemas/1.0.0/"
source = "./plugins/linux-desktop"


def save(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2) + "\n")


save(out / "plugin.json", {"$schema": schema + "plugin.schema.json", **manifest, "author": {"name":"Mayaskara25"}})
save(out / "mcp.json", {"$schema": schema + "mcp.schema.json", "mcpServers": servers})
save(out / "mcp_config.json", {"mcpServers": {"linux-desktop": dict(command="linux-desktop-mcp", args=["plugin"])}})
save(out / ".claude-plugin/plugin.json", {**manifest, "author": {"name":"Mayaskara25"}, "icon":"./.claude-plugin/icon.png", "mcpServers": servers})
save(root / ".claude-plugin/marketplace.json",
     dict(name="linux-desktop-tools", owner=dict(name="Mayaskara25"), metadata=dict(description="Local desktop automation on Linux"),
          plugins=[dict(**manifest, source=source)]))
save(root / ".agents/plugins/marketplace.json",
     dict(name="linux-desktop-tools", plugins=[dict(name=manifest["name"],
          source=dict(source="local", path=source), category="Productivity",
          policy=dict(installation="AVAILABLE", authentication="ON_INSTALL"))]))
for file in (root / "skills/linux-desktop").rglob("*.md"):
    dest = out / file.relative_to(root)
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(file, dest)
