#!/usr/bin/env python3
"""Write the tool tables of using-memory.adoc into the folder given.

It starts the installed server as an agent does and asks it for its tools and
their arguments. The descriptions are in tool-descriptions.txt. A tool without a
description, or a description without a tool, is an error.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

HOME = Path.home()
MAX_PAGES = 50


class Server:
    """The installed server, spoken to over standard input and output."""

    def __init__(self):
        root = HOME / ".ferrosa-memory"
        env = {**os.environ, "FERROSA_MEMORY_CONFIG": str(root / "config" / "ferrosa-memory.toml")}
        self.process = subprocess.Popen(
            [root / "bin" / "ferrosa-memory-mcp"], env=env, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        self.number = 0
        client = {"name": "tool-tables", "version": "1"}
        self.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client})
        self.write({"method": "notifications/initialized", "params": {}})

    def write(self, message: dict) -> None:
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()

    def ask(self, method: str, params: dict) -> dict:
        self.number += 1
        self.write({"id": self.number, "method": method, "params": params})
        for line in self.process.stdout:
            reply = json.loads(line)
            if reply.get("id") == self.number:
                if "result" not in reply:
                    raise SystemExit(f"{method} failed: {reply}")
                return reply["result"]
        raise SystemExit("the server stopped; see ~/.ferrosa-memory/logs/memory-mcp.log")

    def close(self) -> None:
        self.process.stdin.close()
        self.process.wait(timeout=30)


def default_tools(server: Server) -> list:
    """The tools an agent is given when it connects."""
    tools, params = [], {}
    for _ in range(MAX_PAGES):
        page = server.ask("tools/list", params)
        tools += page["tools"]
        if not page.get("nextCursor"):
            return tools
        params = {"cursor": page["nextCursor"]}
    raise SystemExit(f"tools/list did not end after {MAX_PAGES} pages")


def catalogue(server: Server) -> list:
    """Every tool, as the tool all_tools lists them."""
    tools, arguments = [], {"detail": "schema"}
    for _ in range(MAX_PAGES):
        result = server.ask("tools/call", {"name": "all_tools", "arguments": arguments})
        page = json.loads(result["content"][0]["text"])
        if "tools" not in page:
            raise SystemExit(f"all_tools gave no tools: {page}")
        tools += page["tools"]
        cursor = page.get("next_cursor")
        if not page.get("has_more"):
            return tools
        if not cursor:
            raise SystemExit(f"all_tools has more tools but gave no cursor: {sorted(page)}")
        arguments = {"detail": "schema", "cursor": cursor}
    raise SystemExit(f"all_tools did not end after {MAX_PAGES} pages")


def descriptions() -> dict:
    lines = Path(__file__).with_name("tool-descriptions.txt").read_text(encoding="utf-8").splitlines()
    return dict(line.split(": ", 1) for line in lines)


def arguments(schema: dict) -> str:
    required = schema.get("required", [])
    names = sorted(schema.get("properties", {}), key=lambda name: (name not in required, name))
    return ", ".join(f"*`{n}`*" if n in required else f"`{n}`" for n in names) or "none"


def table(tools: list, texts: dict) -> str:
    rows = ['[cols="1,3,2"]', "|===", "| Tool | What it does | Arguments", ""]
    for tool in sorted(tools, key=lambda tool: tool["name"]):
        rows += [f"| `{tool['name']}`", f"| {texts[tool['name']]}", f"| {arguments(tool['inputSchema'])}", ""]
    return "\n".join(rows + ["|==="]) + "\n"


def main(folder: Path) -> None:
    server = Server()
    shown = default_tools(server)
    names = {tool["name"] for tool in shown}
    others = [tool for tool in catalogue(server) if tool["name"] not in names]
    server.close()
    texts = descriptions()
    different = names.union(tool["name"] for tool in others) ^ set(texts)
    if different:
        raise SystemExit(f"tool-descriptions.txt and the server differ: {', '.join(sorted(different))}")
    (folder / "default-tools.adoc").write_text(table(shown, texts), encoding="utf-8")
    (folder / "more-tools.adoc").write_text(table(others, texts), encoding="utf-8")
    print(f"{len(shown)} default tools, {len(others)} other tools")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
