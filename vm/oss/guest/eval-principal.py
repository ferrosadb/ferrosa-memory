#!/usr/bin/env python3
"""Give each eval suite its own tenant, so suites cannot see each other's data.

    eval-principal.py add USERNAME CREDFILE    add a principal with a fresh tenant
    eval-principal.py remove-prefix PREFIX     drop principals named PREFIX*

The memory server takes the tenant from the authenticated principal and owns
the session, ignoring a caller's session_id, so a fresh principal is the only
way to start an eval on an empty scope without wiping the database. The caller
reloads the server (SIGHUP) afterwards.

`add` writes USERNAME's password only to CREDFILE (0600) as KEY=VALUE lines,
the same keys provision-tenant emits. The auth file keeps the SHA-256 only.
Data written under removed principals stays in the database; only the login
goes.
"""

from __future__ import annotations

import hashlib
import os
import re
import secrets
import sys
import uuid
from pathlib import Path

AUTH = Path("/etc/ferrosa-oss-eval/secrets/http-auth.toml")
NAME = re.compile(r"^eval-[A-Za-z0-9._-]{1,80}$")


def write_owner_only(path: Path, text: str) -> None:
    tmp = path.with_name(f".{path.name}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as handle:
        handle.write(text)
    os.replace(tmp, path)


def blocks(text: str) -> tuple[str, list[str]]:
    """Split an auth file into its preamble and its [[principal]] blocks."""
    parts = re.split(r"(?m)^(?=\[\[principal\]\]\s*$)", text)
    return parts[0], parts[1:]


def username_of(block: str) -> str:
    match = re.search(r'(?m)^username\s*=\s*"([^"]*)"', block)
    if not match:
        sys.exit("eval-principal.py: a [[principal]] block has no username")
    return match.group(1)


def add(username: str, credfile: Path) -> None:
    if not NAME.match(username):
        sys.exit(f"eval-principal.py: {username!r} must match {NAME.pattern}")
    text = AUTH.read_text()
    if username in {username_of(b) for b in blocks(text)[1]}:
        sys.exit(f"eval-principal.py: {username} already exists")
    password = secrets.token_hex(24)
    tenant = uuid.uuid4()
    digest = hashlib.sha256(password.encode()).hexdigest()
    block = f'\n[[principal]]\nusername = "{username}"\npassword_sha256 = "{digest}"\ntenant_id = "{tenant}"\n'
    write_owner_only(credfile, f"FERROSA_MEMORY_TENANT_ID={tenant}\nFERROSA_MEMORY_MCP_USER={username}\n"
                               f"FERROSA_MEMORY_MCP_PASSWORD={password}\n")
    write_owner_only(AUTH, text.rstrip("\n") + "\n" + block)
    print(f"eval-principal.py: added {username} (tenant {tenant})")


def remove_prefix(prefix: str) -> None:
    if not prefix.startswith("eval-"):
        sys.exit("eval-principal.py: refusing to remove principals outside the eval- namespace")
    preamble, kept = blocks(AUTH.read_text())
    remaining = [b for b in kept if not username_of(b).startswith(prefix)]
    if len(remaining) == len(kept):
        print(f"eval-principal.py: no principals named {prefix}*")
        return
    write_owner_only(AUTH, preamble + "".join(remaining))
    print(f"eval-principal.py: removed {len(kept) - len(remaining)} principal(s) named {prefix}*")


def main() -> int:
    # The memory server runs as the auth file's owner. Rewritten as root, the
    # file becomes root:root 0600 and the next provision cannot read it.
    if AUTH.exists() and os.geteuid() != AUTH.stat().st_uid:
        sys.exit(f"eval-principal.py: run as the owner of {AUTH} (uid {AUTH.stat().st_uid}), not with sudo")
    if len(sys.argv) == 4 and sys.argv[1] == "add":
        add(sys.argv[2], Path(sys.argv[3]))
    elif len(sys.argv) == 3 and sys.argv[1] == "remove-prefix":
        remove_prefix(sys.argv[2])
    else:
        sys.exit(__doc__)
    return 0


if __name__ == "__main__":
    sys.exit(main())
