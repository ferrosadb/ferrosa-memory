#!/usr/bin/env python3
"""Host-side health and smoke check of the ferrosa-oss-eval VM.

    vm/oss/smoke.sh            (pipes the client credential in; use this)

Reads the Authorization header value on stdin (from guest/client-auth.sh),
never from argv or a file on the host. Checks, failing loudly on the first
that does not hold:

  1. Ferrosa /readyz through the 29090 forward;
  2. ferrosa-memory-mcp /healthz/ready through the 53971 forward;
  3. MCP initialize + tools/list (ingest and search are offered);
  4. ingest of a fact carrying a fresh marker, then search finds it.
"""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.request
import uuid

FERROSA_READY = "http://127.0.0.1:29090/readyz"
MCP_BASE = "http://127.0.0.1:53971"


def fail(message: str) -> None:
    sys.exit(f"[smoke] FAILED: {message}")


def get(url: str) -> tuple[int, str]:
    try:
        with urllib.request.urlopen(url, timeout=10) as resp:
            return resp.status, resp.read().decode()
    except urllib.error.HTTPError as err:
        return err.code, err.read().decode()
    except OSError as err:
        fail(f"GET {url}: {err}")
        raise


class Mcp:
    def __init__(self, auth: str) -> None:
        self.auth = auth
        self.next_id = 1

    def call(self, method: str, params: dict) -> dict:
        body = json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}).encode()
        self.next_id += 1
        req = urllib.request.Request(f"{MCP_BASE}/mcp", data=body, method="POST", headers={
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "Authorization": self.auth,
        })
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                parsed = json.loads(resp.read().decode())
        except urllib.error.HTTPError as err:
            fail(f"{method}: HTTP {err.code}: {err.read().decode()[:500]}")
        if "error" in parsed:
            fail(f"{method}: {parsed['error']}")
        return parsed["result"]

    def tool(self, name: str, arguments: dict) -> str:
        result = self.call("tools/call", {"name": name, "arguments": arguments})
        if result.get("isError"):
            fail(f"tool {name}: {json.dumps(result)[:800]}")
        return json.dumps(result)


def main() -> int:
    auth = sys.stdin.readline().strip()
    if not auth.startswith("Basic "):
        fail("no Authorization value on stdin (run through vm/oss/smoke.sh)")

    status, body = get(FERROSA_READY)
    if status != 200:
        fail(f"Ferrosa {FERROSA_READY} -> {status}: {body[:300]}")
    print(f"[smoke] ferrosa readyz: {status}")
    status, body = get(f"{MCP_BASE}/healthz/ready")
    if status != 200:
        fail(f"memory /healthz/ready -> {status}: {body[:500]}")
    print(f"[smoke] memory healthz/ready: {status}")
    print(f"[smoke] memory version: {get(f'{MCP_BASE}/version')[1].strip()[:200]}")

    mcp = Mcp(auth)
    init = mcp.call("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                    "clientInfo": {"name": "ferrosa-oss-eval-smoke", "version": "1"}})
    print(f"[smoke] initialize: server {init.get('serverInfo')}")
    names, cursor = [], None
    for _ in range(256):  # tools/list is paginated; bounded like setup.sh's check
        page = mcp.call("tools/list", {"cursor": cursor} if cursor else {})
        names += [t["name"] for t in page.get("tools", [])]
        cursor = page.get("nextCursor")
        if not cursor:
            break
    else:
        fail("tools/list exceeded 256 pages")
    for needed in ("ingest", "search"):
        if needed not in names:
            fail(f"tools/list lacks {needed}: {names}")
    print(f"[smoke] tools/list: {len(names)} tools")

    marker = f"quillfern{uuid.uuid4().hex[:10]}"
    session = str(uuid.uuid4())
    started = time.monotonic()
    mcp.tool("ingest", {"content": f"The {marker} lighthouse keeps its logbooks in copper cabinets.",
                        "entity_type": "fact", "entity_name": marker, "session_id": session})
    print(f"[smoke] ingest {marker}: {time.monotonic() - started:.2f}s")
    for attempt in range(20):
        started = time.monotonic()
        found = mcp.tool("search", {"query": f"{marker} copper cabinets", "session_id": session})
        if marker in found:
            print(f"[smoke] search found {marker} on attempt {attempt + 1}: {time.monotonic() - started:.2f}s")
            return 0
        time.sleep(1)
    fail(f"search never returned {marker}; last response: {found[:800]}")
    return 1


if __name__ == "__main__":
    sys.exit(main())
