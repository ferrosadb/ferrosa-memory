#!/usr/bin/env python3
"""Render a vm/oss template, substituting @NAME@ placeholders.

    render.py TEMPLATE OUT [NAME=value ...] [NAME=@file:/path ...]

A value written `@file:/path` is read from that file, so a secret reaches the
rendered file without passing through argv, the environment or the terminal.
OUT is written owner-only (0600) via a sibling temp file and an atomic rename.

Fails, naming the placeholder, if the template uses a name that was not given
or a given name that the template does not use: both are wiring mistakes.
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path


def parse_values(pairs: list[str]) -> dict[str, str]:
    values: dict[str, str] = {}
    for pair in pairs:
        name, sep, value = pair.partition("=")
        if not sep or not re.fullmatch(r"[A-Z][A-Z0-9_]*", name):
            sys.exit(f"render.py: bad substitution {name!r}; expected NAME=value")
        if value.startswith("@file:"):
            value = Path(value[len("@file:"):]).read_text().strip()
            if not value:
                sys.exit(f"render.py: {name} file is empty")
        values[name] = value
    return values


def main() -> int:
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    template, out = Path(sys.argv[1]), Path(sys.argv[2])
    values = parse_values(sys.argv[3:])
    text = template.read_text()
    used = set(re.findall(r"@([A-Z][A-Z0-9_]*)@", text))
    missing = sorted(used - values.keys())
    unused = sorted(values.keys() - used)
    if missing or unused:
        sys.exit(f"render.py: {template.name}: missing {missing}, unused {unused}")
    for name, value in values.items():
        text = text.replace(f"@{name}@", value)
    tmp = out.with_name(f".{out.name}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as handle:
        handle.write(text)
    os.replace(tmp, out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
