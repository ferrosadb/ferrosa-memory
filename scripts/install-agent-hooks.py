#!/usr/bin/env python3
"""Install Ferrosa Memory lifecycle hook wrappers for local agent harnesses.

The installer is intentionally conservative:
- it always writes executable wrapper scripts under ~/.config/ferrosa-memory/hooks
- it patches Claude Code and Codex settings JSON when available
- it patches Hermes YAML only when the block it owns is literally empty, and
  otherwise writes a snippet instead of rewriting a hand-edited config
- for the Hermes harness it also installs the ferrosa MemoryProvider plugin, sets
  memory.provider, registers the ferrosa-memory MCP server, and appends the
  checkout's skills/ directory to skills.external_dirs — all idempotently, so a
  fresh install is fully wired rather than half wired
- it writes snippets for anything it cannot safely patch automatically
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import shutil
import stat
import subprocess
import time
import urllib.error
import urllib.request
from pathlib import Path


DEFAULT_MCP_URL = "http://127.0.0.1:18765/mcp"
DEFAULT_INSTALL_DIR = Path.home() / ".config" / "ferrosa-memory" / "hooks"
KNOWN_HARNESSES = ("codex", "claude", "goose", "hermes", "pi")
GOOSE_EXTENSION_NAME = "ferrosa-memory"
# Hermes wiring: the memory provider name, the MCP server name under
# ``mcp_servers``, and the provider plugin files (ferrosa-hermes/setup.sh copies
# the same three).
HERMES_MEMORY_PROVIDER = "ferrosa"
HERMES_MCP_SERVER_NAME = "ferrosa-memory"
HERMES_PLUGIN_FILES = ("__init__.py", "plugin.yaml", "README.md")
# The three surfaces Hermes is wired on apart from hooks and MCP, with the label the
# run log prints for each. One list, so the outcome that carries them, the paths that
# skip them, and the reporter that prints them cannot drift apart.
HERMES_WIRING_SURFACES = (
    ("provider plugin", "provider_registration"),
    ("memory.provider", "memory_provider_registration"),
    ("skills.external_dirs", "skills_registration"),
)


def log(message: str) -> None:
    print(f"[install-agent-hooks] {message}")


def shell_quote(value: str) -> str:
    return "'" + value.replace("'", "'\"'\"'") + "'"


# Documentation placeholder that must never be written as an active credential, and
# must be rejected if a caller passes it (e.g. by accidentally capturing the commented
# template line). HTTP headers are single-line, so an embedded newline is always invalid.
AUTH_HEADER_PLACEHOLDER = "Basic <base64 user:password>"


def validate_auth_header(value: str) -> str:
    """Validate an Authorization header value before it is persisted to the hook env.

    Guards the 2026-06-15 footgun where ``grep``-ing the env for the auth header also
    matched the commented placeholder, producing a two-line value that urllib later
    rejects at request time with ``ValueError: Invalid header value``. Returns the
    stripped header; raises ``ValueError`` for empty, multi-line, or placeholder input.
    """
    cleaned = value.strip()
    if not cleaned:
        raise ValueError("auth header is empty")
    if "\n" in cleaned or "\r" in cleaned:
        raise ValueError(
            "auth header must be a single line (found an embedded newline) — you likely "
            "captured the commented placeholder too; pass only the real header value"
        )
    if "<base64" in cleaned or cleaned == AUTH_HEADER_PLACEHOLDER:
        raise ValueError("auth header is the documentation placeholder, not a real credential")
    return cleaned


def has_usable_auth(auth_header: str | None, mcp_user: str | None, mcp_password: str | None) -> bool:
    """True when the configured env can authenticate: a non-empty header, or a full
    user+password pair (a lone user or lone password cannot build a Basic header)."""
    if auth_header and auth_header.strip():
        return True
    return bool(mcp_user and mcp_password)


def auth_consistency_error(
    server_requires_auth: bool,
    auth_header: str | None,
    mcp_user: str | None,
    mcp_password: str | None,
) -> str | None:
    """Return an error message if the auth posture is inconsistent, else ``None``.

    The failure we guard against: the MCP endpoint requires auth (401 unauthenticated)
    but the hook env has no usable credentials, which installs hooks that silently 401.
    """
    if server_requires_auth and not has_usable_auth(auth_header, mcp_user, mcp_password):
        return (
            "MCP endpoint requires auth (responds 401 unauthenticated) but no usable "
            "credentials are configured. Pass --auth-header, or --mcp-user with "
            "--mcp-password. Installing now would produce hooks that silently fail with 401."
        )
    return None


def probe_auth_required(mcp_url: str, timeout: float = 5.0) -> bool | None:
    """Probe the MCP endpoint unauthenticated. Returns True if it rejects the request
    (401/403), False if it accepts it, or None if the endpoint is unreachable."""
    body = json.dumps({"jsonrpc": "2.0", "method": "tools/list", "id": 1}).encode()
    req = urllib.request.Request(
        mcp_url, data=body, headers={"Content-Type": "application/json"}, method="POST"
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status in (401, 403)
    except urllib.error.HTTPError as exc:
        return exc.code in (401, 403)
    except (urllib.error.URLError, OSError):
        return None


def repo_root() -> Path:
    return Path(__file__).resolve().parents[1]


def command_exists(name: str) -> bool:
    return shutil.which(name) is not None


def detect_harnesses(home: Path | None = None) -> list[str]:
    """Detect harnesses from their commands or user configuration directories.

    ``home`` keeps repair runs and tests hermetic. Production callers use the
    current user's home directory, while tests can supply an empty temporary
    directory without accidentally inspecting or updating a real installation.
    """
    found: list[str] = []
    home = (home or Path.home()).expanduser()
    if command_exists("codex") or (home / ".codex").exists():
        found.append("codex")
    if command_exists("claude") or (home / ".claude").exists():
        found.append("claude")
    if command_exists("goose") or (home / ".config" / "goose").exists():
        found.append("goose")
    if command_exists("hermes") or (home / ".hermes").exists():
        found.append("hermes")
    if command_exists("pi") or (home / ".pi").exists():
        found.append("pi")
    return found


def selected_harnesses(value: str, home: Path | None = None) -> list[str]:
    if value == "auto":
        detected = detect_harnesses(home)
        return detected if detected else ["generic"]
    if value == "all":
        return list(KNOWN_HARNESSES)
    return [value]


def write_executable(path: Path, text: str) -> None:
    path.write_text(text)
    mode = path.stat().st_mode
    path.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def ensure_env_line(lines: list[str], key: str, line: str, replace: bool = False, replace_if_contains: str | None = None) -> None:
    prefix = f"export {key}="
    for index, existing in enumerate(lines):
        if existing.startswith(prefix):
            if replace or (replace_if_contains is not None and replace_if_contains in existing):
                lines[index] = line
            return
    lines.append(line)


def write_hook_env(
    env_path: Path,
    mcp_url: str,
    auth_header: str | None = None,
    mcp_user: str | None = None,
    mcp_password: str | None = None,
    tenant_id: str | None = None,
) -> None:
    if auth_header is not None:
        auth_header = validate_auth_header(auth_header)
    if env_path.exists():
        lines = env_path.read_text().splitlines()
    else:
        lines = [
            "# Ferrosa Memory agent hook environment.",
            "# Uncomment one auth style if your MCP endpoint requires auth.",
            "# export FERROSA_MEMORY_MCP_USER='ferrosa_user'",
            "# export FERROSA_MEMORY_MCP_PASSWORD='ferrosa_user'",
            "# Set FERROSA_MEMORY_AUTH_HEADER to your full Authorization header value if the endpoint requires it.",
            "# Set FERROSA_MEMORY_HOOK_EMBED_MISSING=true after configuring an embedding provider.",
            "# Memory capture: every capture is announced before it happens, and can be stopped",
            "# with FERROSA_MEMORY_CAPTURE=off (below) or by creating a NO_CAPTURE file in the",
            "# directory named by FERROSA_MEMORY_HOOK_DIR. Nothing is captured without an announcement.",
        ]
    ensure_env_line(lines, "FERROSA_MEMORY_MCP_URL", f"export FERROSA_MEMORY_MCP_URL={shell_quote(mcp_url)}", replace=True)
    if auth_header is not None:
        ensure_env_line(lines, "FERROSA_MEMORY_AUTH_HEADER", f"export FERROSA_MEMORY_AUTH_HEADER={shell_quote(auth_header)}", replace=True)
    if mcp_user is not None:
        ensure_env_line(lines, "FERROSA_MEMORY_MCP_USER", f"export FERROSA_MEMORY_MCP_USER={shell_quote(mcp_user)}", replace=True)
    if mcp_password is not None:
        ensure_env_line(lines, "FERROSA_MEMORY_MCP_PASSWORD", f"export FERROSA_MEMORY_MCP_PASSWORD={shell_quote(mcp_password)}", replace=True)
    if tenant_id is not None:
        # The server derives a request's tenant from the authenticated
        # principal and rejects a mismatched client tenant; the hook must send
        # THIS install's tenant (from `ferrosa-memory provision-tenant`), not a
        # shared default, or ingests are silently dropped.
        ensure_env_line(lines, "FERROSA_MEMORY_TENANT_ID", f"export FERROSA_MEMORY_TENANT_ID={shell_quote(tenant_id)}", replace=True)
    ensure_env_line(
        lines,
        "FERROSA_MEMORY_HOOK_TIMEOUT",
        "export FERROSA_MEMORY_HOOK_TIMEOUT=${FERROSA_MEMORY_HOOK_TIMEOUT:-8}",
        replace_if_contains=":-2.5",
    )
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_SEARCH_LIMIT", "export FERROSA_MEMORY_HOOK_SEARCH_LIMIT=${FERROSA_MEMORY_HOOK_SEARCH_LIMIT:-5}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_MIN_SCORE", "export FERROSA_MEMORY_HOOK_MIN_SCORE=${FERROSA_MEMORY_HOOK_MIN_SCORE:-0.0}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE", "export FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE=${FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE:-1.0}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT", "export FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT=${FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT:-true}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_INCLUDE_HINTS", "export FERROSA_MEMORY_HOOK_INCLUDE_HINTS=${FERROSA_MEMORY_HOOK_INCLUDE_HINTS:-false}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS", "export FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS=${FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS:-2}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_ALLOWED_KINDS", "export FERROSA_MEMORY_HOOK_ALLOWED_KINDS=${FERROSA_MEMORY_HOOK_ALLOWED_KINDS:-episodic,procedural,semantic}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_CAPTURE_SEGMENTS", "export FERROSA_MEMORY_HOOK_CAPTURE_SEGMENTS=${FERROSA_MEMORY_HOOK_CAPTURE_SEGMENTS:-true}")
    # The hooks' own state directory: the wrappers live here, so this is where
    # the capture stop switch (NO_CAPTURE) and the per-turn capture notices go.
    # It is written out rather than derived from the wrapper's own path, because
    # the hook is also run by hand and by the installer's --verify, and both need
    # to find the same switch.
    ensure_env_line(
        lines,
        "FERROSA_MEMORY_HOOK_DIR",
        f'export FERROSA_MEMORY_HOOK_DIR="${{FERROSA_MEMORY_HOOK_DIR:-{env_path.parent}}}"',
    )
    # Every capture is announced before it happens; this stops them. `on` is
    # written rather than left unset so the switch is discoverable in the file
    # the operator will open.
    ensure_env_line(lines, "FERROSA_MEMORY_CAPTURE", "export FERROSA_MEMORY_CAPTURE=${FERROSA_MEMORY_CAPTURE:-on}")
    ensure_env_line(lines, "FERROSA_MEMORY_NOTICE", "export FERROSA_MEMORY_NOTICE=${FERROSA_MEMORY_NOTICE:-on}")
    ensure_env_line(lines, "FERROSA_MEMORY_HOOK_EMBED_MISSING", "export FERROSA_MEMORY_HOOK_EMBED_MISSING=${FERROSA_MEMORY_HOOK_EMBED_MISSING:-false}")
    if not any("FERROSA_MEMORY_HOOK_EMBED_MISSING=true" in line for line in lines):
        lines.append("# Set FERROSA_MEMORY_HOOK_EMBED_MISSING=true after configuring an embedding provider.")
    env_path.write_text("\n".join(lines).rstrip() + "\n")
    env_path.chmod(0o600)


def wrapper_format(harness: str) -> str:
    if harness == "codex":
        return "codex-json"
    if harness == "hermes":
        return "hermes-json"
    if harness == "claude":
        return "codex-json"
    # Goose, Pi, and generic wrappers use plain text. Goose has no lifecycle
    # hook configuration surface, but a wrapper remains available for a manual
    # integration if Goose adds one in the future.
    return "plain"


def create_wrappers(
    install_dir: Path,
    hook_path: Path,
    mcp_url: str,
    harnesses: list[str],
    auth_header: str | None = None,
    mcp_user: str | None = None,
    mcp_password: str | None = None,
    tenant_id: str | None = None,
) -> dict[str, dict[str, str]]:
    install_dir.mkdir(parents=True, exist_ok=True)
    env_path = install_dir / "env"
    write_hook_env(env_path, mcp_url, auth_header=auth_header, mcp_user=mcp_user, mcp_password=mcp_password, tenant_id=tenant_id)

    wrappers: dict[str, dict[str, str]] = {}
    for harness in harnesses:
        fmt = wrapper_format(harness)
        start = install_dir / f"{harness}-session-start.sh"
        recall = install_dir / f"{harness}-recall.sh"
        ingest = install_dir / f"{harness}-ingest-turn.sh"
        common = "\n".join(
            [
                "#!/usr/bin/env bash",
                "set -euo pipefail",
                f"ENV_FILE={shell_quote(str(env_path))}",
                "[ -f \"$ENV_FILE\" ] && . \"$ENV_FILE\"",
                f"HOOK={shell_quote(str(hook_path))}",
                "",
            ]
        )
        write_executable(
            start,
            common
            + "exec python3 \"$HOOK\" "
            + f"--harness {harness} --format {fmt} --mode session-start --event session-start \"$@\"\n",
        )
        write_executable(
            recall,
            common
            + "exec python3 \"$HOOK\" "
            + f"--harness {harness} --format {fmt} --mode recall --event pre-turn \"$@\"\n",
        )
        write_executable(
            ingest,
            common
            + "# Announce, then capture. The operator is told exactly what this turn will\n"
            + "# write to memory before it is written, and the ingest step refuses to write\n"
            + "# without the notice this leaves. Both steps get the SAME payload, so the\n"
            + "# notice is about this turn and no other.\n"
            + 'payload="$(cat)"\n'
            + f"printf '%s' \"$payload\" | python3 \"$HOOK\" --harness {harness} --format plain --mode announce --event turn-end || true\n"
            + f"exec python3 \"$HOOK\" --harness {harness} --format plain --mode ingest-turn --event turn-end \"$@\" <<<\"$payload\"\n",
        )
        wrappers[harness] = {
            "session_start": str(start),
            "recall": str(recall),
            "ingest_turn": str(ingest),
        }
    return wrappers


def backup(path: Path) -> Path:
    stamp = time.strftime("%Y%m%d%H%M%S")
    backup_path = path.with_name(f"{path.name}.bak-ferrosa-hooks-{stamp}")
    shutil.copy2(path, backup_path)
    return backup_path


DEFAULT_HOOK_TIMEOUT_SECONDS = 10


def hook_entry(command: str, timeout: int = DEFAULT_HOOK_TIMEOUT_SECONDS) -> dict[str, object]:
    return {"type": "command", "command": command, "timeout": timeout}


def codex_hook_entry(
    command: str,
    status_message: str,
    timeout: int = DEFAULT_HOOK_TIMEOUT_SECONDS,
) -> dict[str, object]:
    return {"type": "command", "command": command, "timeout": timeout, "statusMessage": status_message}


def hook_command_target(command: str) -> str:
    """Resolve a hook command to the file path it runs, for comparison.

    The same script appears in config three ways — absolute, ``"$HOME/..."`` and
    ``"~/..."`` — so identity is the resolved path, not the text. Without this,
    porting an installed entry to the portable form looks like a new hook and
    the installer adds a second copy that fires alongside the first.
    """
    text = command.strip()
    if len(text) > 1 and text[0] == text[-1] and text[0] in ("'", '"'):
        text = text[1:-1]
    home = str(Path.home())
    text = text.replace("${HOME}", home).replace("$HOME", home)
    if text == "~" or text.startswith("~/"):
        text = home + text[1:]
    return os.path.normpath(text)


def portable_hook_command(path: str, home: Path | None = None) -> str:
    """Render a hook command without naming one machine's home directory.

    Hook config is a shared artifact: it is committed in a repo, synced between
    machines, or copied to another host. An absolute home path is correct on the
    machine that wrote it and fails everywhere else with a missing-script error
    that the harness reports as "Blocked by hook" rather than as a config bug.
    A path under the home directory becomes ``"$HOME/<relative>"`` (quoted, so a
    home with spaces still works). Anything else stays absolute: it cannot be
    expressed relative to ``$HOME``.
    """
    target = Path(path).expanduser()
    base = (home or Path.home()).expanduser()
    try:
        relative = target.relative_to(base)
    except ValueError:
        return path
    return f'"$HOME/{relative.as_posix()}"'


def ensure_hook(settings: dict[str, object], event: str, command: str, matcher: str | None = None) -> bool:
    hooks = settings.setdefault("hooks", {})
    if not isinstance(hooks, dict):
        raise ValueError("settings.hooks exists but is not an object")
    event_entries = hooks.setdefault(event, [])
    if not isinstance(event_entries, list):
        raise ValueError(f"settings.hooks.{event} exists but is not a list")
    for entry in event_entries:
        if not isinstance(entry, dict):
            continue
        for hook in entry.get("hooks", []) or []:
            if not isinstance(hook, dict):
                continue
            if hook_command_target(str(hook.get("command", ""))) != hook_command_target(command):
                continue
            changed = False
            if hook.get("command") != command:
                hook["command"] = command
                changed = True
            if hook.get("timeout") != DEFAULT_HOOK_TIMEOUT_SECONDS:
                hook["timeout"] = DEFAULT_HOOK_TIMEOUT_SECONDS
                changed = True
            return changed
    new_entry: dict[str, object] = {"hooks": [hook_entry(command)]}
    if matcher is not None:
        new_entry["matcher"] = matcher
    event_entries.append(new_entry)
    return True



def ensure_hook_with_entry(
    settings: dict[str, object],
    event: str,
    command: str,
    entry: dict[str, object],
    matcher: str | None = None,
) -> bool:
    hooks = settings.setdefault("hooks", {})
    if not isinstance(hooks, dict):
        raise ValueError("settings.hooks exists but is not an object")
    event_entries = hooks.setdefault(event, [])
    if not isinstance(event_entries, list):
        raise ValueError(f"settings.hooks.{event} exists but is not a list")
    for existing in event_entries:
        if not isinstance(existing, dict):
            continue
        for hook in existing.get("hooks", []) or []:
            if not isinstance(hook, dict):
                continue
            if hook_command_target(str(hook.get("command", ""))) != hook_command_target(command):
                continue
            changed = False
            for key, value in entry.items():
                if hook.get(key) != value:
                    hook[key] = value
                    changed = True
            return changed
    new_entry: dict[str, object] = {"hooks": [entry]}
    if matcher is not None:
        new_entry["matcher"] = matcher
    event_entries.append(new_entry)
    return True


def registration_result(
    status: str,
    detail: str,
    *,
    error: str | None = None,
) -> dict[str, str | None]:
    """Build the registration shape persisted for a single harness surface."""
    return {"status": status, "detail": detail, "error": error}


def mcp_auth_headers(
    auth_header: str | None,
    mcp_user: str | None,
    mcp_password: str | None,
) -> dict[str, str]:
    """Return MCP headers only when this invocation supplied usable credentials."""
    if auth_header:
        return {"Authorization": auth_header}
    if mcp_user and mcp_password:
        credentials = base64.b64encode(f"{mcp_user}:{mcp_password}".encode()).decode()
        return {"Authorization": f"Basic {credentials}"}
    return {}


def ensure_mcp_server(settings: dict[str, object], name: str, desired: dict[str, object]) -> bool:
    """Create or update one named MCP server without disturbing other servers."""
    servers = settings.setdefault("mcpServers", {})
    if not isinstance(servers, dict):
        raise ValueError("settings.mcpServers exists but is not an object")
    existing = servers.get(name)
    if existing is None:
        servers[name] = desired
        return True
    if not isinstance(existing, dict):
        raise ValueError(f"settings.mcpServers.{name} exists but is not an object")

    changed = False
    for key, value in desired.items():
        if existing.get(key) != value:
            existing[key] = value
            changed = True
    return changed


def configure_claude(
    settings_path: Path,
    wrappers: dict[str, str],
    mcp_url: str | None,
    dry_run: bool,
    auth_header: str | None = None,
    mcp_user: str | None = None,
    mcp_password: str | None = None,
) -> tuple[dict[str, str | None], dict[str, str | None]]:
    """Register Claude lifecycle hooks and the Ferrosa Memory HTTP MCP server.

    Claude Code accepts both settings under ``~/.claude/settings.json``. Missing
    settings are created as an empty JSON object, then patched atomically so a
    late Claude installation can be repaired on the next automatic run.
    """
    existed = settings_path.exists()
    if existed:
        settings = json.loads(settings_path.read_text())
        if not isinstance(settings, dict):
            raise ValueError(f"{settings_path} exists but is not a JSON object")
    else:
        settings: dict[str, object] = {}

    hooks_changed = False
    session_start = portable_hook_command(wrappers["session_start"])
    recall = portable_hook_command(wrappers["recall"])
    ingest_turn = portable_hook_command(wrappers["ingest_turn"])
    hooks_changed |= ensure_hook(settings, "SessionStart", session_start)
    hooks_changed |= ensure_hook(settings, "UserPromptSubmit", recall)
    hooks_changed |= ensure_hook(settings, "Stop", ingest_turn)
    hooks_changed |= ensure_hook(settings, "SubagentStop", ingest_turn)
    hooks_changed |= ensure_hook(settings, "PreCompact", ingest_turn)

    # Elevation. Two events, and only one of them installed is a flow broken in
    # a way that looks like nothing: without PreToolUse the agent hangs on a
    # password prompt, without Stop it files requests into a void.
    elevation_dir = Path(wrappers["ingest_turn"]).parent
    if install_elevation_hooks(elevation_dir, dry_run=False):
        hooks_changed = True
    hooks_changed |= ensure_hook(
        settings, "Stop", portable_hook_command(str(elevation_dir / "elevation-admit.py"))
    )
    hooks_changed |= ensure_hook(
        settings,
        "PreToolUse",
        portable_hook_command(str(elevation_dir / "elevation-required.sh")),
        matcher="Bash",
    )

    mcp_changed = False
    mcp_result = registration_result("not_applicable", "Claude MCP registration was not requested")
    if mcp_url is not None:
        mcp_server: dict[str, object] = {"type": "http", "url": mcp_url}
        headers = mcp_auth_headers(auth_header, mcp_user, mcp_password)
        if headers:
            mcp_server["headers"] = headers
        mcp_changed = ensure_mcp_server(settings, GOOSE_EXTENSION_NAME, mcp_server)

    if not hooks_changed and not mcp_changed:
        return (
            registration_result("already_registered", f"Claude hooks already registered in {settings_path}"),
            mcp_result
            if mcp_url is None
            else registration_result("already_registered", f"Claude MCP already registered in {settings_path}"),
        )

    if dry_run:
        return (
            registration_result(
                "dry_run" if hooks_changed else "already_registered",
                f"Dry run: would update Claude hooks in {settings_path}"
                if hooks_changed
                else f"Claude hooks already registered in {settings_path}",
            ),
            mcp_result
            if mcp_url is None
            else registration_result(
                "dry_run" if mcp_changed else "already_registered",
                f"Dry run: would update Claude MCP registration in {settings_path}"
                if mcp_changed
                else f"Claude MCP already registered in {settings_path}",
            ),
        )

    settings_path.parent.mkdir(parents=True, exist_ok=True)
    backup_path = backup(settings_path) if existed else None
    settings_path.write_text(json.dumps(settings, indent=2) + "\n")
    action = "Created" if not existed else "Patched"
    backup_detail = f" (backup: {backup_path})" if backup_path else ""
    return (
        registration_result(
            "created" if not existed else "updated" if hooks_changed else "already_registered",
            f"{action} Claude settings hooks at {settings_path}{backup_detail}"
            if hooks_changed
            else f"Claude hooks already registered in {settings_path}",
        ),
        mcp_result
        if mcp_url is None
        else registration_result(
            "created" if not existed else "updated" if mcp_changed else "already_registered",
            f"{action} Claude MCP registration at {settings_path}{backup_detail}"
            if mcp_changed
            else f"Claude MCP already registered in {settings_path}",
        ),
    )


def patch_claude(settings_path: Path, wrappers: dict[str, str], dry_run: bool) -> str:
    """Backward-compatible hook-only Claude patch entry point.

    ``main`` calls ``configure_claude`` to register both surfaces together. This
    helper retains the older string return used by callers that only need hook
    setup while inheriting safe creation of a missing settings file.
    """
    hook_result, _ = configure_claude(
        settings_path,
        wrappers,
        None,
        dry_run,
    )
    return hook_result["detail"] or ""


def patch_codex(hooks_path: Path, wrappers: dict[str, str], dry_run: bool) -> str:
    settings: dict[str, object]
    if hooks_path.exists():
        settings = json.loads(hooks_path.read_text())
        if not isinstance(settings, dict):
            raise ValueError(f"{hooks_path} exists but is not a JSON object")
    else:
        settings = {}
    changed = False
    session_start = portable_hook_command(wrappers["session_start"])
    recall = portable_hook_command(wrappers["recall"])
    ingest_turn = portable_hook_command(wrappers["ingest_turn"])
    changed |= ensure_hook_with_entry(
        settings,
        "SessionStart",
        session_start,
        codex_hook_entry(session_start, "Starting Ferrosa Memory session"),
    )
    changed |= ensure_hook_with_entry(
        settings,
        "UserPromptSubmit",
        recall,
        codex_hook_entry(recall, "Loading Ferrosa Memory context"),
    )
    changed |= ensure_hook_with_entry(
        settings,
        "Stop",
        ingest_turn,
        codex_hook_entry(ingest_turn, "Saving Ferrosa Memory turn"),
    )
    changed |= ensure_hook_with_entry(
        settings,
        "SubagentStop",
        ingest_turn,
        codex_hook_entry(ingest_turn, "Saving Ferrosa Memory subagent turn"),
    )
    changed |= ensure_hook_with_entry(
        settings,
        "PreCompact",
        ingest_turn,
        codex_hook_entry(ingest_turn, "Saving Ferrosa Memory context before compaction"),
    )

    # Install the Forge-first PreToolUse hook for Bash commands. This nudges
    # agents toward Forge MCP tools (project_summary, test_summary, cargo, etc.)
    # instead of raw shell output that wastes tokens.
    forge_first_changed = install_forge_first_hook(settings, hooks_path, dry_run)

    # Install the AGENTS.md template with the Forge-first decision table.
    agents_md_changed = install_agents_template(hooks_path.parent / "AGENTS.md", dry_run)

    if not changed and not forge_first_changed and not agents_md_changed:
        return f"Codex hooks already include Ferrosa Memory hooks: {hooks_path}"
    if dry_run:
        return f"Dry run: would patch Codex hooks at {hooks_path}"
    hooks_path.parent.mkdir(parents=True, exist_ok=True)
    backup_path = backup(hooks_path) if hooks_path.exists() else None
    hooks_path.write_text(json.dumps(settings, indent=2) + "\n")
    parts = []
    if changed:
        parts.append("Patched Codex hooks")
    if forge_first_changed:
        parts.append("installed forge-first PreToolUse hook")
    if agents_md_changed:
        parts.append("installed AGENTS.md template")
    detail = ", ".join(parts)
    if backup_path:
        return f"{detail} at {hooks_path} (backup: {backup_path})"
    return f"{detail} at {hooks_path}"


def install_elevation_hooks(install_dir: Path, dry_run: bool) -> bool:
    """Install the two hooks that turn a needed sudo into a request a human sees.

    They ship in this repo so an image or an installer carries them. A hook that
    exists only on the machine it was authored on protects that machine and
    nothing else -- and an agent on a fresh guest hangs on a password prompt
    instead of asking.

    `elevation-required.sh` (PreToolUse on Bash) blocks a sudo and tells the
    agent how to ask. `elevation-admit.py` (Stop) admits the requests filed
    during the turn and reports any it rejected.

    `elevation.py` goes with them: the admit hook imports it, and a hook whose
    module is missing fails on every turn end.

    Returns True if anything changed, so a repeat run of setup.sh is quiet.
    """
    source = Path(__file__).resolve().parent
    wanted = [
        (source / "hooks" / "elevation-required.sh", True),
        (source / "hooks" / "elevation-admit.py", True),
        (source / "elevation.py", False),
    ]
    changed = False
    for src, executable in wanted:
        if not src.exists():
            continue
        dst = install_dir / src.name
        if dst.exists() and dst.read_text() == src.read_text():
            continue
        changed = True
        if not dry_run:
            install_dir.mkdir(parents=True, exist_ok=True)
            if executable:
                write_executable(dst, src.read_text())
            else:
                dst.write_text(src.read_text())
    return changed


def install_forge_first_hook(
    settings: dict[str, object], hooks_path: Path, dry_run: bool
) -> bool:
    """Install forge-first.sh into hooks_path.parent/hooks/ and register it.

    Returns True if the hook script or the PreToolUse entry changed. The caller
    owns the hooks.json write and passes the settings it is already editing:
    this function must not read-modify-write the same file, because the caller's
    later write would discard the entry — which re-added it on every run.
    """
    codex_hooks_dir = hooks_path.parent / "hooks"
    script_src = Path(__file__).resolve().parent / "hooks" / "forge-first.sh"
    if not script_src.exists():
        return False
    script_dst = codex_hooks_dir / "forge-first.sh"
    codex_hooks_dir.mkdir(parents=True, exist_ok=True)
    script_changed = False
    if not script_dst.exists() or script_dst.read_text() != script_src.read_text():
        if not dry_run:
            write_executable(script_dst, script_src.read_text())
        script_changed = True

    command = portable_hook_command(str(script_dst))
    entry_changed = ensure_hook_with_entry(
        settings,
        "PreToolUse",
        command,
        codex_hook_entry(command, "Checking Forge-first policy"),
        matcher="Bash",
    )
    return script_changed or entry_changed


def install_agents_template(agents_path: Path, dry_run: bool) -> bool:
    """Install the AGENTS.md template with the Forge-first decision table.

    Does not overwrite an existing AGENTS.md if it already contains the
    Forge-first marker, so re-runs are safe.
    """
    template_src = Path(__file__).resolve().parent / "hooks" / "agents-template.md"
    if not template_src.exists():
        return False
    marker = "Forge-first: prefer MCP tools over raw shell output"
    if agents_path.exists():
        existing = agents_path.read_text()
        if marker in existing:
            return False
        # Append to existing AGENTS.md rather than overwriting.
        if not dry_run:
            agents_path.write_text(existing.rstrip() + "\n\n---\n\n" + template_src.read_text())
        return True
    if not dry_run:
        agents_path.parent.mkdir(parents=True, exist_ok=True)
        agents_path.write_text(template_src.read_text())
    return True


def hermes_block(wrappers: dict[str, str]) -> str:
    return "\n".join(
        [
            "hooks:",
            "  on_session_start:",
            f"    - command: {json.dumps(wrappers['session_start'])}",
            f"      timeout: {DEFAULT_HOOK_TIMEOUT_SECONDS}",
            "  pre_llm_call:",
            f"    - command: {json.dumps(wrappers['recall'])}",
            f"      timeout: {DEFAULT_HOOK_TIMEOUT_SECONDS}",
            "  on_session_end:",
            f"    - command: {json.dumps(wrappers['ingest_turn'])}",
            f"      timeout: {DEFAULT_HOOK_TIMEOUT_SECONDS}",
            "  on_session_finalize:",
            f"    - command: {json.dumps(wrappers['ingest_turn'])}",
            f"      timeout: {DEFAULT_HOOK_TIMEOUT_SECONDS}",
            "",
        ]
    )


# ── Hermes wiring ────────────────────────────────────────────────────────────
# A fresh install has to leave Hermes fully wired. The hook block alone is not
# that: Hermes also has to reach the memory provider (plugin + memory.provider),
# the MCP server (mcp_servers), and this checkout's skill tree. skills.external_dirs
# must be a YAML LIST — a scalar there is read as no entries at all, so no external
# skill directory would ever load.
#
# The repo ships no YAML dependency on purpose, so these edits are text surgery with
# the same conservative contract as the Goose patcher: we touch only the keys we own,
# we back up before writing, and anything we cannot parse we leave alone and hand the
# operator a snippet instead of guessing.


def hermes_skills_dir() -> Path:
    """This checkout's ``skills/`` directory — the copy versioned with the product."""
    return repo_root() / "skills"


def hermes_plugin_source(explicit: Path | None = None) -> Path | None:
    """Locate the ``ferrosa-hermes`` MemoryProvider plugin source (a sibling checkout).

    ``None`` means the plugin cannot be installed from here — e.g. this script was
    bundled into an app payload without its sibling — which the caller records as a
    skip rather than failing the whole install.
    """
    candidates: list[Path] = []
    if explicit is not None:
        candidates.append(explicit.expanduser())
    candidates.append(repo_root().parent / "ferrosa-hermes" / "plugin")
    candidates.append(repo_root() / "ferrosa-hermes" / "plugin")
    for candidate in candidates:
        if (candidate / "__init__.py").is_file():
            return candidate
    return None


def hermes_plugin_layout(hermes_home: Path) -> tuple[str, Path]:
    """Detect the Hermes layout exactly as ``ferrosa-hermes/setup.sh`` does.

    host      — installer-style tree at ``$HERMES_HOME/hermes-agent``; plugins live
                under ``.../plugins/memory/<name>``.
    container — official image: read-only agent at ``/opt/hermes`` with the ``hermes``
                CLI on PATH, writable plugins at ``$HERMES_HOME/plugins/<name>``.
    """
    if (hermes_home / "hermes-agent").is_dir():
        return "host", hermes_home / "hermes-agent" / "plugins" / "memory" / HERMES_MEMORY_PROVIDER
    if command_exists("hermes"):
        return "container", hermes_home / "plugins" / HERMES_MEMORY_PROVIDER
    return "unknown", hermes_home / "plugins" / HERMES_MEMORY_PROVIDER


def hermes_provider_config_path(hermes_home: Path) -> Path:
    """Where the provider plugin reads its saved MCP URL.

    Layout-independent: ``plugin/__init__.py::_load_saved_config`` always reads
    ``$HERMES_HOME/plugins/ferrosa/config.json``, so that path is written in the host
    layout too (as ``setup.sh`` also does).
    """
    return hermes_home / "plugins" / HERMES_MEMORY_PROVIDER / "config.json"


def install_hermes_provider_plugin(
    hermes_home: Path,
    mcp_url: str,
    dry_run: bool,
    plugin_src: Path | None = None,
) -> dict[str, str | None]:
    """Install or refresh the ferrosa MemoryProvider plugin into the detected layout."""
    layout, plugin_dir = hermes_plugin_layout(hermes_home)
    source = hermes_plugin_source(plugin_src)
    if source is None:
        return registration_result(
            "skipped",
            "the ferrosa-hermes/plugin source was not found next to this checkout, so the "
            "memory provider plugin cannot be installed from here",
            error="plugin source not found",
        )
    if layout == "unknown":
        return registration_result(
            "requires_manual_action",
            f"Hermes layout not detected under {hermes_home}: no "
            f"{hermes_home / 'hermes-agent'} directory and no 'hermes' on PATH. "
            "Install Hermes first, then re-run the installer.",
        )
    if dry_run:
        return registration_result(
            "dry_run",
            f"Dry run: would install the {layout}-layout provider plugin to {plugin_dir}",
        )

    fresh_install = not any((plugin_dir / name).is_file() for name in HERMES_PLUGIN_FILES) and not (
        hermes_provider_config_path(hermes_home).is_file()
    )
    plugin_dir.mkdir(parents=True, exist_ok=True)
    refreshed: list[str] = []
    for name in HERMES_PLUGIN_FILES:
        src = source / name
        if not src.is_file():
            continue
        dst = plugin_dir / name
        desired = src.read_text()
        if dst.is_file() and dst.read_text() == desired:
            continue
        if dst.is_file():
            backup(dst)
        dst.write_text(desired)
        refreshed.append(name)

    # The plugin resolves its MCP URL from this file (env var first, then here).
    config_path = hermes_provider_config_path(hermes_home)
    desired_config = json.dumps({"url": mcp_url}, indent=2) + "\n"
    config_changed = not (config_path.is_file() and config_path.read_text() == desired_config)
    if config_changed:
        config_path.parent.mkdir(parents=True, exist_ok=True)
        if config_path.is_file():
            backup(config_path)
        config_path.write_text(desired_config)

    if refreshed or config_changed:
        detail = f"Installed provider plugin ({layout} layout) at {plugin_dir}"
        if refreshed:
            detail += f" [refreshed: {', '.join(refreshed)}]"
        return registration_result(
            "created" if fresh_install else "updated",
            detail + f"; wrote {config_path}",
        )
    return registration_result(
        "already_registered",
        f"Provider plugin ({layout} layout) already current at {plugin_dir}",
    )


def redact_url_credentials(url: str) -> str:
    """``http://user:pass@host/mcp`` -> ``http://***@host/mcp`` for logs and messages."""
    return re.sub(r"^(?P<scheme>[a-z][a-z0-9+.-]*://)[^@/]*@", r"\g<scheme>***@", url, flags=re.IGNORECASE)


def _disable_ssl_verify(url: str) -> bool:
    """True for a loopback HTTPS endpoint, where a self-signed cert is expected.

    A remote endpoint keeps verification on: silently downgrading TLS for a server we
    do not control would be worse than an install that needs one manual edit.
    """
    match = re.match(r"^https://(?:[^@/]*@)?(?P<host>[^:/?#]+)", url.strip(), re.IGNORECASE)
    if match is None:
        return False
    host = match.group("host").strip("[]").lower()
    return host in {"localhost", "127.0.0.1", "::1"} or host.startswith("127.")


def _append_top_level(text: str, block: str) -> str:
    prefix = text.rstrip()
    if prefix:
        prefix += "\n"
    return prefix + block


def _top_level_block(lines: list[str], key: str) -> tuple[int, int] | None:
    """Span ``[start, end)`` of a top-level ``key:`` mapping, else ``None``.

    A one-line inline value (``key: {}``, ``key: value``) is its own span. Deliberately
    narrow rather than a general YAML parser: the same contract as the Goose patcher —
    we edit only the mappings we document and refuse rather than guess at a form we were
    not written for.
    """
    exact = re.compile(rf"^{re.escape(key)}:\s*(?:#.*)?$")
    for index, raw in enumerate(lines):
        value = raw.rstrip("\r\n")
        if exact.fullmatch(value):
            end = index + 1
            while end < len(lines):
                candidate = lines[end]
                stripped = candidate.strip()
                if not stripped or candidate.lstrip().startswith("#") or candidate[0].isspace():
                    end += 1
                    continue
                break
            return index, end
        if value.startswith(f"{key}:"):
            return index, index + 1
    return None


def _indented_block(lines: list[str], start: int, end: int, key: str, indent: int) -> tuple[int, int] | None:
    """Span of a ``key:`` entry indented ``indent`` spaces inside ``[start, end)``."""
    pad = " " * indent
    exact = re.compile(rf"^{pad}{re.escape(key)}:\s*(?:#.*)?$")
    inline = re.compile(rf"^{pad}{re.escape(key)}:\s*\S")
    deeper = " " * (indent + 1)
    for index in range(start + 1, end):
        raw = lines[index].rstrip("\r\n")
        if exact.fullmatch(raw):
            stop = index + 1
            while stop < end:
                candidate = lines[stop]
                stripped = candidate.strip()
                if not stripped or candidate.lstrip().startswith("#") or candidate.startswith(deeper):
                    stop += 1
                    continue
                break
            return index, stop
        if inline.match(raw):
            return index, index + 1
    return None


def _insert_index(lines: list[str], start: int, end: int) -> int:
    """Where to append a new child inside a block: after its last content line."""
    index = end
    while index - 1 > start and not lines[index - 1].strip():
        index -= 1
    return index


def _inline_value(line: str, key: str, indent: int = 0) -> str:
    """Value of an inline ``key: value`` line, with a trailing comment removed."""
    text = line.rstrip("\r\n")
    prefix = " " * indent + f"{key}:"
    if not text.startswith(prefix):
        return ""
    remainder = text[len(prefix):].strip()
    if "#" in remainder and not remainder.startswith(("'", '"', "[")):
        remainder = remainder.split("#", 1)[0].strip()
    return remainder


def _scalar_tokens(value: str) -> list[str] | None:
    """A scalar or flow-sequence value as tokens; ``None`` when it cannot be safely rewritten."""
    text = value.strip()
    if text in ("", "{}", "[]"):
        return []
    if text.startswith("["):
        if not text.endswith("]"):
            return None
        inner = text[1:-1].strip()
        return [] if not inner else [token.strip().strip("\"'") for token in inner.split(",")]
    if text.startswith("{") or "&" in text or "*" in text:
        return None
    return [text.strip("\"'")]


def _normalize_path_entry(value: str) -> str:
    text = value.strip().strip("\"'")
    return os.path.normpath(os.path.expanduser(text)) if text else ""


def _edit_hermes_hooks(text: str, wrappers: dict[str, str]) -> tuple[str, str]:
    """Own the hooks block only when it is absent or literally empty.

    A second run must not report a change (or ask for a manual merge) because of the
    block this installer itself wrote, so an existing block that already carries every
    wrapper command counts as registered. Anything else non-empty is the operator's.
    """
    block = hermes_block(wrappers)
    wanted = [json.dumps(wrappers[key]) for key in ("session_start", "recall", "ingest_turn")]
    if "hooks: {}" in text:
        return text.replace("hooks: {}", block.rstrip(), 1), "updated"
    lines = text.splitlines(keepends=True)
    span = _top_level_block(lines, "hooks")
    if span is None:
        return _append_top_level(text, block), "created"
    start, end = span
    content = [
        line for line in lines[start + 1 : end] if line.strip() and not line.lstrip().startswith("#")
    ]
    if not content:
        return "".join(lines[:start] + block.splitlines(keepends=True) + lines[end:]), "updated"
    if all(any(needle in line for line in content) for needle in wanted):
        return text, "already_registered"
    return text, "requires_manual_action"


def _edit_memory_provider(text: str) -> tuple[str, str]:
    """Set ``memory.provider`` without disturbing a provider the operator chose."""
    lines = text.splitlines(keepends=True)
    block = _top_level_block(lines, "memory")
    if block is None:
        return _append_top_level(text, f"memory:\n  provider: {HERMES_MEMORY_PROVIDER}\n"), "created"
    start, end = block
    if _inline_value(lines[start], "memory") == "{}":
        rendered = ["memory:\n", f"  provider: {HERMES_MEMORY_PROVIDER}\n"]
        return "".join(lines[:start] + rendered + lines[end:]), "created"
    child = _indented_block(lines, start, end, "provider", 2)
    if child is None:
        index = _insert_index(lines, start, end)
        rendered = [f"  provider: {HERMES_MEMORY_PROVIDER}\n"]
        return "".join(lines[:index] + rendered + lines[index:]), "created"
    child_start, child_end = child
    current = _inline_value(lines[child_start], "provider", 2).strip("\"'")
    if current == HERMES_MEMORY_PROVIDER:
        return text, "already_registered"
    if current in ("", "null", "~"):
        # An empty value is the built-in default, not a hand-picked backend.
        rendered = [f"  provider: {HERMES_MEMORY_PROVIDER}\n"]
        return "".join(lines[:child_start] + rendered + lines[child_end:]), "updated"
    return text, "requires_manual_action"


def _edit_external_dirs(text: str, directory: Path) -> tuple[str, str]:
    """Ensure ``skills.external_dirs`` is a YAML LIST containing ``directory``.

    Hermes reads this key through a list parser, so a scalar value is silently ignored
    and no external skill directory would ever load. A scalar is therefore upgraded to a
    one-element list rather than left in place; existing entries are never dropped.
    """
    entry = str(directory)
    wanted = _normalize_path_entry(entry)
    lines = text.splitlines(keepends=True)
    block = _top_level_block(lines, "skills")
    if block is None:
        return _append_top_level(text, f"skills:\n  external_dirs:\n    - {entry}\n"), "created"
    start, end = block
    child = _indented_block(lines, start, end, "external_dirs", 2)
    if child is None:
        index = _insert_index(lines, start, end)
        rendered = ["  external_dirs:\n", f"    - {entry}\n"]
        return "".join(lines[:index] + rendered + lines[index:]), "created"

    child_start, child_end = child
    raw_value = _inline_value(lines[child_start], "external_dirs", 2)
    if child_end == child_start + 1:
        tokens = _scalar_tokens(raw_value)
        if tokens is None:
            return text, "requires_manual_action"
        tokens = [token for token in tokens if token]
        if not tokens:
            rendered = ["  external_dirs:\n", f"    - {entry}\n"]
            return "".join(lines[:child_start] + rendered + lines[child_end:]), "created"
        is_flow = raw_value.strip().startswith("[")
        present = wanted in (_normalize_path_entry(token) for token in tokens)
        if is_flow and present:
            return text, "already_registered"
        rendered = ["  external_dirs:\n"] + [f"    - {token}\n" for token in tokens]
        if not present:
            rendered.append(f"    - {entry}\n")
        return "".join(lines[:child_start] + rendered + lines[child_end:]), "appended" if is_flow else "upgraded_scalar"

    items: list[str] = []
    for line in lines[child_start + 1 : child_end]:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        match = re.fullmatch(r"-\s*(?P<value>.+?)\s*", stripped)
        if match is None:
            return text, "requires_manual_action"
        items.append(re.split(r"\s+#", match.group("value"), maxsplit=1)[0].strip())
    if wanted in (_normalize_path_entry(item) for item in items):
        return text, "already_registered"
    index = _insert_index(lines, child_start, child_end)
    return "".join(lines[:index] + [f"    - {entry}\n"] + lines[index:]), "appended"


def _mcp_entry_lines(mcp_url: str, headers: dict[str, str], ssl_verify: bool) -> list[str]:
    """The ``mcp_servers`` entry for the ferrosa-memory HTTP endpoint (two-space indent)."""
    lines = [
        f"  {HERMES_MCP_SERVER_NAME}:\n",
        f"    url: {json.dumps(mcp_url)}\n",
        "    supports_parallel_tool_calls: true\n",
    ]
    if ssl_verify:
        lines.append("    ssl_verify: false\n")
    if headers:
        lines.append("    headers:\n")
        lines.extend(f"      {name}: {json.dumps(value)}\n" for name, value in headers.items())
    return lines


def _set_entry_scalar(
    lines: list[str],
    entry_start: int,
    entry_end: int,
    key: str,
    rendered: str,
) -> tuple[list[str], bool]:
    """Set a four-space-indented scalar inside one MCP server entry."""
    desired = f"    {key}: {rendered}\n"
    child = _indented_block(lines, entry_start, entry_end, key, 4)
    if child is None:
        index = _insert_index(lines, entry_start, entry_end)
        return lines[:index] + [desired] + lines[index:], True
    child_start, child_end = child
    if lines[child_start:child_end] == [desired]:
        return lines, False
    return lines[:child_start] + [desired] + lines[child_end:], True


def _merge_entry_headers(
    lines: list[str],
    entry_start: int,
    entry_end: int,
    headers: dict[str, str],
) -> tuple[list[str], bool]:
    """Upsert the Authorization header, keeping header names we do not own."""
    if not headers:
        return lines, False
    desired = [f"      {name}: {json.dumps(value)}\n" for name, value in headers.items()]
    child = _indented_block(lines, entry_start, entry_end, "headers", 4)
    if child is None:
        index = _insert_index(lines, entry_start, entry_end)
        return lines[:index] + ["    headers:\n"] + desired + lines[index:], True
    child_start, child_end = child
    if child_end == child_start + 1:
        if _inline_value(lines[child_start], "headers", 4) != "{}":
            raise ValueError(
                f"mcp_servers.{HERMES_MCP_SERVER_NAME}.headers is inline and cannot be safely "
                "merged; add the Authorization header by hand instead"
            )
        return lines[:child_start] + ["    headers:\n"] + desired + lines[child_end:], True

    owned = set(headers)

    def header_name(line: str) -> str | None:
        match = re.match(r"^      (?P<name>[^:#]+):", line)
        return match.group("name").strip() if match else None

    merged = (
        ["    headers:\n"]
        + [line for line in lines[child_start + 1 : child_end] if header_name(line) not in owned]
        + desired
    )
    if merged == lines[child_start:child_end]:
        return lines, False
    return lines[:child_start] + merged + lines[child_end:], True


def _edit_mcp_server(
    text: str,
    mcp_url: str,
    headers: dict[str, str],
    ssl_verify: bool,
) -> tuple[str, str]:
    """Register the ferrosa-memory MCP server under ``mcp_servers`` idempotently."""
    lines = text.splitlines(keepends=True)
    entry = _mcp_entry_lines(mcp_url, headers, ssl_verify)
    block = _top_level_block(lines, "mcp_servers")
    if block is None:
        return _append_top_level(text, "mcp_servers:\n" + "".join(entry)), "created"
    start, end = block
    if _inline_value(lines[start], "mcp_servers") == "{}":
        return "".join(lines[:start] + ["mcp_servers:\n"] + entry + lines[end:]), "created"
    child = _indented_block(lines, start, end, HERMES_MCP_SERVER_NAME, 2)
    if child is None:
        index = _insert_index(lines, start, end)
        return "".join(lines[:index] + entry + lines[index:]), "created"

    def entry_span() -> tuple[int, int]:
        current = _top_level_block(lines, "mcp_servers")
        assert current is not None
        found = _indented_block(lines, current[0], current[1], HERMES_MCP_SERVER_NAME, 2)
        assert found is not None
        return found

    # A stdio entry of the same name is not ours to convert to an HTTP one.
    entry_start, entry_end = entry_span()
    if (
        _indented_block(lines, entry_start, entry_end, "command", 4) is not None
        and _indented_block(lines, entry_start, entry_end, "url", 4) is None
    ):
        raise ValueError(
            f"mcp_servers.{HERMES_MCP_SERVER_NAME} is a stdio (command:) entry this installer "
            "did not write; leaving it untouched"
        )

    changed = False
    for key, rendered in (
        ("url", json.dumps(mcp_url)),
        ("supports_parallel_tool_calls", "true"),
    ):
        entry_start, entry_end = entry_span()
        lines, touched = _set_entry_scalar(lines, entry_start, entry_end, key, rendered)
        changed = changed or touched
    if ssl_verify:
        entry_start, entry_end = entry_span()
        lines, touched = _set_entry_scalar(lines, entry_start, entry_end, "ssl_verify", "false")
        changed = changed or touched
    entry_start, entry_end = entry_span()
    lines, touched = _merge_entry_headers(lines, entry_start, entry_end, headers)
    changed = changed or touched

    return ("".join(lines), "updated") if changed else (text, "already_registered")


def hermes_config_snippet(
    mcp_url: str,
    headers: dict[str, str],
    skills_dir: Path,
    wrappers: dict[str, str] | None = None,
) -> str:
    """The exact Hermes config fragments this installer wanted to apply."""
    parts = [
        "# Ferrosa Memory — Hermes config fragments.",
        "# Merge these into $HERMES_HOME/config.yaml, then verify with:",
        "#   hermes mcp test ferrosa-memory",
        "#   hermes memory status",
        "",
    ]
    if wrappers:
        parts.extend([hermes_block(wrappers).rstrip(), ""])
    parts.extend(
        [
            f"memory:\n  provider: {HERMES_MEMORY_PROVIDER}",
            "",
            f"skills:\n  external_dirs:\n    - {skills_dir}",
            "",
            "mcp_servers:\n"
            + "".join(_mcp_entry_lines(mcp_url, headers, _disable_ssl_verify(mcp_url))).rstrip(),
            "",
        ]
    )
    return "\n".join(parts)


_HERMES_CHANGED_STATUSES = ("created", "updated", "appended", "upgraded_scalar")


def configure_hermes(
    config_path: Path,
    hermes_home: Path,
    install_dir: Path,
    wrappers: dict[str, str],
    mcp_url: str,
    skills_dir: Path,
    dry_run: bool,
    plugin_src: Path | None = None,
    auth_header: str | None = None,
    mcp_user: str | None = None,
    mcp_password: str | None = None,
) -> dict[str, object]:
    """Wire the Hermes harness up completely, idempotently.

    Installs the provider plugin, owns the hooks block, sets ``memory.provider``,
    registers the MCP server, and appends this checkout's ``skills/`` directory to
    ``skills.external_dirs``. A key the installer does not own is never clobbered:
    the operator gets a snippet with the exact fragment to paste plus a
    ``required_action`` naming what to do, and nothing is rewritten in place.
    """
    layout, plugin_dir = hermes_plugin_layout(hermes_home)
    plugin = install_hermes_provider_plugin(hermes_home, mcp_url, dry_run, plugin_src)
    headers = mcp_auth_headers(auth_header, mcp_user, mcp_password)
    display_url = redact_url_credentials(mcp_url)

    existed = config_path.exists()
    original = config_path.read_text() if existed else ""
    if existed:
        text, hooks_status = _edit_hermes_hooks(original, wrappers)
    else:
        text, hooks_status = hermes_block(wrappers) + "hooks_auto_accept: false\n", "created"

    text, provider_status = _edit_memory_provider(text)
    text, dirs_status = _edit_external_dirs(text, skills_dir)
    try:
        text, mcp_status = _edit_mcp_server(text, mcp_url, headers, _disable_ssl_verify(mcp_url))
        mcp_error: str | None = None
    except ValueError as exc:
        mcp_status, mcp_error = "requires_manual_action", str(exc)

    would_change = text != original
    backup_path: Path | None = None
    if would_change and not dry_run:
        config_path.parent.mkdir(parents=True, exist_ok=True)
        if existed:
            backup_path = backup(config_path)
        config_path.write_text(text)

    def report(status_value: str, detail: str) -> dict[str, str | None]:
        if dry_run and would_change and status_value in _HERMES_CHANGED_STATUSES:
            return registration_result("dry_run", f"Dry run: would update {config_path}")
        return registration_result(status_value, detail)

    hook_detail = {
        "created": f"Wrote the Hermes hook block to {config_path}",
        "updated": f"Replaced the empty Hermes hooks block in {config_path}",
        "already_registered": f"The Ferrosa hook block is already installed in {config_path}",
        "requires_manual_action": (
            f"Hermes config has a non-empty or custom hooks block; snippet written only: {config_path}"
        ),
    }[hooks_status]
    provider_detail = {
        "already_registered": f"memory.provider is already {HERMES_MEMORY_PROVIDER} in {config_path}",
        "requires_manual_action": (
            f"memory.provider holds another value in {config_path}; snippet written only (set "
            f"memory.provider: {HERMES_MEMORY_PROVIDER} by hand to switch backends)"
        ),
    }.get(provider_status) or f"Set memory.provider: {HERMES_MEMORY_PROVIDER} in {config_path}"
    dirs_detail = {
        "created": f"Added skills.external_dirs with {skills_dir} in {config_path}",
        "appended": f"Appended {skills_dir} to skills.external_dirs in {config_path}",
        "upgraded_scalar": (
            f"Upgraded the scalar skills.external_dirs to a YAML list including {skills_dir} in "
            f"{config_path} (a scalar is ignored by Hermes, so no external skill dir would load)"
        ),
        "already_registered": f"{skills_dir} is already in skills.external_dirs in {config_path}",
        "requires_manual_action": (
            f"skills.external_dirs in {config_path} is not a form this installer can edit safely; "
            f"snippet written only (it must be a YAML list containing {skills_dir})"
        ),
    }[dirs_status]
    mcp_detail = {
        "created": f"Registered the {HERMES_MCP_SERVER_NAME} MCP server in {config_path} (url: {display_url})",
        "updated": f"Updated the {HERMES_MCP_SERVER_NAME} MCP server in {config_path} (url: {display_url})",
        "already_registered": f"{HERMES_MCP_SERVER_NAME} is already registered in {config_path}",
    }.get(mcp_status) or (
        f"{mcp_error or 'the mcp_servers entry could not be edited safely'}; snippet written only. "
        f"Register it with `hermes mcp add {HERMES_MCP_SERVER_NAME} --url {display_url}` (interactive) "
        "or by pasting the mcp_servers fragment from the snippet instead."
    )

    manual: list[str] = []
    if hooks_status == "requires_manual_action":
        manual.append(f"the existing hooks block in {config_path} is not empty, so the Ferrosa hook block was not applied")
    if provider_status == "requires_manual_action":
        manual.append(f"memory.provider in {config_path} is set to another provider")
    if dirs_status == "requires_manual_action":
        manual.append(f"skills.external_dirs in {config_path} could not be edited safely")
    if mcp_status == "requires_manual_action":
        manual.append(mcp_error or "the mcp_servers entry could not be edited safely")

    snippet_path = install_dir / "hermes-config-snippet.yaml"
    if manual:
        install_dir.mkdir(parents=True, exist_ok=True)
        snippet_path.write_text(
            hermes_config_snippet(
                mcp_url,
                headers,
                skills_dir,
                wrappers=wrappers if hooks_status == "requires_manual_action" else None,
            )
        )

    required_action: str | None = None
    if manual:
        required_action = (
            f"Merge the Ferrosa Memory fragments into {config_path} by hand: "
            + "; ".join(manual)
            + f". Snippet: {snippet_path}. Then verify with: hermes mcp test {HERMES_MCP_SERVER_NAME}"
        )
    elif str(plugin["status"]) in ("skipped", "requires_manual_action"):
        required_action = (
            f"Install the ferrosa MemoryProvider plugin into {plugin_dir} from the ferrosa-hermes "
            "checkout (plugin/__init__.py, plugin.yaml, README.md) and write "
            f'{hermes_provider_config_path(hermes_home)} as {{"url": "{display_url}"}}. '
            "Then verify with: hermes memory status"
        )

    return {
        "layout": layout,
        "plugin_dir": str(plugin_dir),
        "provider_registration": report(str(plugin["status"]), str(plugin["detail"])),
        "hook_registration": report(hooks_status, hook_detail),
        "memory_provider_registration": report(provider_status, provider_detail),
        "skills_registration": report(dirs_status, dirs_detail),
        "mcp_registration": report(mcp_status, mcp_detail),
        "config_backup": str(backup_path) if backup_path else None,
        "snippet": str(snippet_path) if manual else None,
        "required_action": required_action,
    }


def goose_extension_block(mcp_url: str, headers: dict[str, str]) -> str:
    """Render Goose's streamable HTTP MCP extension configuration."""
    lines = [
        f"  {GOOSE_EXTENSION_NAME}:",
        "    type: streamable_http",
        f"    uri: {json.dumps(mcp_url)}",
    ]
    if headers:
        lines.append("    headers:")
        lines.extend(f"      {name}: {json.dumps(value)}" for name, value in headers.items())
    lines.extend(
        [
            "    envs: {}",
            "    enabled: true",
            "    timeout: 300",
            "",
        ]
    )
    return "\n".join(lines)


def goose_extensions_span(lines: list[str]) -> tuple[int, int] | None:
    """Find the root ``extensions`` mapping and its indented child span.

    This is intentionally narrow rather than a general YAML parser: we only
    edit Goose's documented root mapping and otherwise fail with a repair action
    instead of risking comments, anchors, or an inline mapping we cannot merge.
    """
    for index, line in enumerate(lines):
        value = line.rstrip("\r\n")
        if re.fullmatch(r"extensions:\s*(?:#.*)?", value):
            end = index + 1
            while end < len(lines):
                candidate = lines[end]
                stripped = candidate.strip()
                if not stripped or candidate.lstrip().startswith("#") or candidate[0].isspace():
                    end += 1
                    continue
                break
            return index, end
        if re.fullmatch(r"extensions:\s*\{\}\s*(?:#.*)?", value):
            return index, index + 1
        if value.strip().startswith("extensions:"):
            raise ValueError(
                "Goose config has an inline or non-mapping extensions value; "
                "add the Ferrosa Memory extension manually instead of rewriting it"
            )
    return None


def goose_extension_span(lines: list[str], start: int, end: int) -> tuple[int, int] | None:
    entry = re.compile(rf"^  {re.escape(GOOSE_EXTENSION_NAME)}:\s*(?:#.*)?$")
    entry_start = next(
        (index for index in range(start + 1, end) if entry.fullmatch(lines[index].rstrip("\r\n"))),
        None,
    )
    if entry_start is None:
        return None
    entry_end = entry_start + 1
    while entry_end < end:
        candidate = lines[entry_end]
        if candidate.startswith("  ") and not candidate.startswith("    ") and candidate.strip():
            break
        entry_end += 1
    return entry_start, entry_end


def goose_field_spans(lines: list[str]) -> dict[str, tuple[int, int]]:
    """Return field spans for one indented Goose extension mapping."""
    fields: dict[str, tuple[int, int]] = {}
    index = 1
    field = re.compile(r"^    (?P<name>[A-Za-z][A-Za-z0-9_-]*):")
    while index < len(lines):
        match = field.match(lines[index])
        if not match:
            index += 1
            continue
        end = index + 1
        while end < len(lines) and not field.match(lines[end]):
            end += 1
        fields[match.group("name")] = (index, end)
        index = end
    return fields


def merged_goose_headers(existing: list[str], headers: dict[str, str]) -> list[str]:
    """Merge the supplied headers into an existing block without losing others."""
    if not headers:
        return existing
    first = existing[0].rstrip("\r\n")
    if re.fullmatch(r"    headers:\s*\{\}\s*(?:#.*)?", first):
        return ["    headers:\n"] + [
            f"      {name}: {json.dumps(value)}\n" for name, value in headers.items()
        ]
    if not re.fullmatch(r"    headers:\s*(?:#.*)?", first):
        raise ValueError("Goose extension has inline headers that cannot be safely merged")

    header_names = set(headers)
    merged = [existing[0]]
    for line in existing[1:]:
        match = re.match(r"^      (?P<name>[^:#]+):", line)
        if match and match.group("name") in header_names:
            continue
        merged.append(line)
    merged.extend(f"      {name}: {json.dumps(value)}\n" for name, value in headers.items())
    return merged


def merge_goose_extension(
    existing: list[str],
    mcp_url: str,
    headers: dict[str, str],
) -> list[str]:
    """Update Ferrosa-owned transport fields while retaining user extension fields."""
    fields = goose_field_spans(existing)
    merged = [existing[0]]
    index = 1
    seen: set[str] = set()
    while index < len(existing):
        field = next((name for name, span in fields.items() if span[0] == index), None)
        if field is None:
            merged.append(existing[index])
            index += 1
            continue
        _, end = fields[field]
        seen.add(field)
        if field == "type":
            merged.append("    type: streamable_http\n")
        elif field == "uri":
            merged.append(f"    uri: {json.dumps(mcp_url)}\n")
        elif field in {"cmd", "args"}:
            pass
        elif field == "headers":
            merged.extend(merged_goose_headers(existing[index:end], headers))
        elif field == "enabled":
            merged.append("    enabled: true\n")
        else:
            merged.extend(existing[index:end])
        index = end

    if "type" not in seen:
        merged.append("    type: streamable_http\n")
    if "uri" not in seen:
        merged.append(f"    uri: {json.dumps(mcp_url)}\n")
    if "headers" not in seen and headers:
        merged.extend(["    headers:\n"] + [f"      {name}: {json.dumps(value)}\n" for name, value in headers.items()])
    if "envs" not in seen:
        merged.append("    envs: {}\n")
    if "enabled" not in seen:
        merged.append("    enabled: true\n")
    if "timeout" not in seen:
        merged.append("    timeout: 300\n")
    return merged


def updated_goose_config(text: str, mcp_url: str, headers: dict[str, str] | None = None) -> tuple[str, bool]:
    """Add or repair the named Goose extension without disturbing other entries."""
    headers = headers or {}
    block = goose_extension_block(mcp_url, headers)
    lines = text.splitlines(keepends=True)
    span = goose_extensions_span(lines)
    if span is None:
        prefix = text.rstrip()
        if prefix:
            prefix += "\n"
        return prefix + "extensions:\n" + block, True

    start, end = span
    empty_mapping = re.fullmatch(
        r"extensions:\s*\{\}\s*(?P<comment>#.*)?", lines[start].rstrip("\r\n")
    )
    if empty_mapping:
        comment = empty_mapping.group("comment")
        lines[start] = f"extensions:{f' {comment}' if comment else ''}\n"
    entry_span = goose_extension_span(lines, start, end)
    if entry_span is None:
        updated = "".join(lines[:end] + block.splitlines(keepends=True) + lines[end:])
        return updated, True

    entry_start, entry_end = entry_span
    merged = merge_goose_extension(lines[entry_start:entry_end], mcp_url, headers)
    updated = "".join(lines[:entry_start] + merged + lines[entry_end:])
    return updated, updated != text


def patch_goose(
    config_path: Path,
    mcp_url: str,
    dry_run: bool,
    auth_header: str | None = None,
    mcp_user: str | None = None,
    mcp_password: str | None = None,
) -> dict[str, str | None]:
    """Idempotently register Ferrosa Memory as a Goose HTTP MCP extension."""
    existed = config_path.exists()
    text = config_path.read_text() if existed else ""
    updated, changed = updated_goose_config(
        text,
        mcp_url,
        mcp_auth_headers(auth_header, mcp_user, mcp_password),
    )
    if not changed:
        return registration_result(
            "already_registered",
            f"Goose MCP already registered in {config_path}",
        )
    if dry_run:
        return registration_result("dry_run", f"Dry run: would update Goose MCP config at {config_path}")

    config_path.parent.mkdir(parents=True, exist_ok=True)
    backup_path = backup(config_path) if existed else None
    config_path.write_text(updated)
    detail = f"Created Goose MCP config at {config_path}"
    if existed:
        detail = f"Patched Goose MCP config at {config_path} (backup: {backup_path})"
    return registration_result("created" if not existed else "updated", detail)


def write_snippets(install_dir: Path, wrappers: dict[str, dict[str, str]]) -> None:
    # Snippets are pasted into a config by hand, so they are held to the same
    # rule as the config the installer writes: no absolute home directory.
    portable = {
        harness: {key: portable_hook_command(value) for key, value in commands.items()}
        for harness, commands in wrappers.items()
    }
    if "claude" in wrappers:
        (install_dir / "claude-settings-snippet.json").write_text(
            json.dumps(
                {
                    "hooks": {
                        "SessionStart": [{"hooks": [hook_entry(portable["claude"]["session_start"])]}],
                        "UserPromptSubmit": [{"hooks": [hook_entry(portable["claude"]["recall"])]}],
                        "Stop": [{"hooks": [hook_entry(portable["claude"]["ingest_turn"])]}],
                        "SubagentStop": [{"hooks": [hook_entry(portable["claude"]["ingest_turn"])]}],
                        "PreCompact": [{"hooks": [hook_entry(portable["claude"]["ingest_turn"])]}],
                    }
                },
                indent=2,
            )
            + "\n"
        )
    if "hermes" in wrappers:
        (install_dir / "hermes-hooks-snippet.yaml").write_text(hermes_block(portable["hermes"]))
    if "codex" in wrappers:
        (install_dir / "codex-hooks-snippet.json").write_text(
            json.dumps(
                {
                    "hooks": {
                        "SessionStart": [
                            {
                                "hooks": [
                                    codex_hook_entry(
                                        portable["codex"]["session_start"],
                                        "Starting Ferrosa Memory session",
                                    )
                                ]
                            }
                        ],
                        "UserPromptSubmit": [
                            {
                                "hooks": [
                                    codex_hook_entry(
                                        portable["codex"]["recall"],
                                        "Loading Ferrosa Memory context",
                                    )
                                ]
                            }
                        ],
                        "Stop": [
                            {
                                "hooks": [
                                    codex_hook_entry(
                                        portable["codex"]["ingest_turn"],
                                        "Saving Ferrosa Memory turn",
                                    )
                                ]
                            }
                        ],
                        "SubagentStop": [
                            {
                                "hooks": [
                                    codex_hook_entry(
                                        portable["codex"]["ingest_turn"],
                                        "Saving Ferrosa Memory subagent turn",
                                    )
                                ]
                            }
                        ],
                        "PreCompact": [
                            {
                                "hooks": [
                                    codex_hook_entry(
                                        portable["codex"]["ingest_turn"],
                                        "Saving Ferrosa Memory context before compaction",
                                    )
                                ]
                            }
                        ],
                    }
                },
                indent=2,
            )
            + "\n"
        )


def verification_command(command: str) -> list[str]:
    try:
        first_line = Path(command).read_text(errors="ignore").splitlines()[0]
    except (IndexError, OSError):
        return [command]
    if first_line.startswith("#!/usr/bin/env bash") or first_line.startswith("#!/bin/bash"):
        return ["bash", command]
    if first_line.startswith("#!/usr/bin/env python3") or first_line.startswith("#!/usr/bin/python3"):
        return ["python3", command]
    return [command]


# ── Pi harness (https://pi.dev) ──────────────────────────────────────────────
# Pi has no JSON/YAML hook config to patch; it auto-loads TypeScript extensions
# from ~/.pi/agent/extensions/*.ts. We install a small extension that wires
# Pi's lifecycle events to the generated wrapper scripts: `before_agent_start`
# runs recall and injects the result; `agent_end` ingests the exchange. The
# extension shells out to the same wrappers as every other harness (which source
# the env file for the MCP url/creds), so there is a single hook implementation.
PI_EXTENSIONS_DIR = Path.home() / ".pi" / "agent" / "extensions"

PI_EXTENSION_TEMPLATE = """\
// Ferrosa Memory — Pi extension. AUTO-GENERATED by install-agent-hooks.py.
// Wires recall (before each agent run) + ingest (after) to the Ferrosa Memory
// hook wrappers. Best-effort and fail-open: it never blocks or breaks Pi if the
// memory server is unavailable.
import { spawn } from "node:child_process";
import type { ExtensionAPI, AgentMessage } from "@mariozechner/pi-coding-agent";

const RECALL_WRAPPER = __RECALL_WRAPPER__;
const INGEST_WRAPPER = __INGEST_WRAPPER__;
const TIMEOUT_MS = 10000;

function runHook(script: string, payload: unknown): Promise<string> {
  return new Promise((resolve) => {
    let out = "";
    let settled = false;
    const finish = (s: string) => {
      if (!settled) {
        settled = true;
        resolve(s);
      }
    };
    let child;
    try {
      child = spawn(script, [], { stdio: ["pipe", "pipe", "ignore"] });
    } catch {
      finish("");
      return;
    }
    const timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {}
      finish("");
    }, TIMEOUT_MS);
    child.stdout?.on("data", (d) => {
      out += d.toString();
    });
    child.on("error", () => {
      clearTimeout(timer);
      finish("");
    });
    child.on("close", () => {
      clearTimeout(timer);
      finish(out);
    });
    try {
      child.stdin?.end(JSON.stringify(payload));
    } catch {
      clearTimeout(timer);
      finish("");
    }
  });
}

function extractText(message: AgentMessage | undefined): string {
  if (!message) return "";
  const content = (message as { content?: unknown }).content;
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content
      .map((b) => (b && typeof (b as { text?: unknown }).text === "string" ? (b as { text: string }).text : ""))
      .filter(Boolean)
      .join("\\n");
  }
  return "";
}

export default function (pi: ExtensionAPI) {
  let lastPrompt = "";

  pi.on("before_agent_start", async (event) => {
    lastPrompt = event.prompt ?? "";
    const recalled = (await runHook(RECALL_WRAPPER, { prompt: lastPrompt })).trim();
    if (!recalled) return undefined;
    return {
      message: { customType: "ferrosa-memory", content: recalled, display: true },
    };
  });

  pi.on("agent_end", async (event) => {
    const messages = (event.messages ?? []) as AgentMessage[];
    let response = "";
    for (let i = messages.length - 1; i >= 0; i--) {
      if ((messages[i] as { role?: string }).role === "assistant") {
        response = extractText(messages[i]);
        break;
      }
    }
    if (!lastPrompt && !response) return;
    await runHook(INGEST_WRAPPER, { prompt: lastPrompt, assistant_response: response });
  });
}
"""


def render_pi_extension(recall_wrapper: str, ingest_wrapper: str) -> str:
    return PI_EXTENSION_TEMPLATE.replace("__RECALL_WRAPPER__", json.dumps(recall_wrapper)).replace(
        "__INGEST_WRAPPER__", json.dumps(ingest_wrapper)
    )


def install_pi_extension(
    pi_wrappers: dict[str, str],
    dry_run: bool,
    extensions_dir: Path = PI_EXTENSIONS_DIR,
) -> str:
    target = extensions_dir / "ferrosa-memory.ts"
    content = render_pi_extension(pi_wrappers["recall"], pi_wrappers["ingest_turn"])
    if dry_run:
        return f"Dry run: would write Pi extension to {target}"
    extensions_dir.mkdir(parents=True, exist_ok=True)
    if target.exists():
        backup(target)
    target.write_text(content)
    return f"Wrote Pi extension to {target} (auto-loaded by Pi)"


def verify_wrapper(command: str, mode: str) -> str:
    payload_dict = {
        "prompt": "Ferrosa Memory hook installer verification prompt",
        "assistant_response": "Ferrosa Memory hook installer verification response",
        "cwd": os.getcwd(),
        "workspace": os.getcwd(),
        "session_id": "00000000-0000-0000-0000-000000000001",
        "turn_id": f"hook-installer-{mode}",
        "hook_event_name": mode,
        "tool_results": [
            {
                "name": "verification",
                "content": "Hook verification captured tool artifact metadata.",
                "status": "ok",
            }
        ],
    }
    payload = json.dumps(payload_dict)
    try:
        proc = subprocess.run(
            verification_command(command),
            input=payload,
            text=True,
            capture_output=True,
            timeout=20,
            check=False,
        )
    except Exception as exc:
        return f"{command}: verification failed to launch: {exc}"
    if proc.returncode != 0:
        return f"{command}: exited {proc.returncode}: {proc.stderr.strip()[:300]}"
    combined = f"{proc.stdout}\n{proc.stderr}"
    failure_markers = (
        "skipped:",
        "turn entity ingest failed:",
        "context segment ingest failed:",
    )
    for marker in failure_markers:
        if marker in combined:
            failure_line = next(
                (line for line in combined.splitlines() if marker in line), marker.rstrip(":"),
            )
            return f"{command}: FAILED (hook write unavailable): {failure_line.strip()[:300]}"
    return f"{command}: ok"


def legacy_registration(detail: str) -> dict[str, str | None]:
    """Translate existing harness patch messages into the manifest result shape."""
    normalized = detail.lower()
    if normalized.startswith("dry run:"):
        return registration_result("dry_run", detail)
    if "already include" in normalized or "already registered" in normalized:
        return registration_result("already_registered", detail)
    if "snippet written only" in normalized:
        return registration_result("requires_manual_action", detail)
    if normalized.startswith("created") or normalized.startswith("wrote"):
        return registration_result("created", detail)
    return registration_result("updated", detail)


def harness_outcome(detected: bool, selection: str) -> dict[str, object]:
    return {
        "detection": {"detected": detected, "selection": selection},
        "hook_registration": registration_result("pending", "Not attempted"),
        "mcp_registration": registration_result("pending", "Not attempted"),
        "required_action": None,
        "error": None,
    }


def hermes_outcome(detected: bool, selection: str) -> dict[str, object]:
    """The Hermes outcome shape, including every surface ``configure_hermes`` reports.

    Held here rather than added on the success path only: a run that skips harness
    configuration, and a run whose Hermes configuration FAILS, both come back through
    the same reporter. When those keys were set only when ``configure_hermes``
    returned, the reporter raised ``KeyError: 'provider_registration'`` after the
    manifest was already on disk -- turning a finished install (or a config error it
    was about to describe) into a failed one.
    """
    outcome = harness_outcome(detected, selection)
    outcome["hermes_layout"] = None
    outcome["config_backup"] = None
    for _, key in HERMES_WIRING_SURFACES:
        outcome[key] = registration_result("pending", "Not attempted")
    return outcome


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--harness",
        choices=["auto", "all", "codex", "claude", "goose", "hermes", "pi", "generic"],
        default="auto",
    )
    parser.add_argument(
        "--home",
        type=Path,
        help="Override the harness home directory. Intended for hermetic repair and test runs.",
    )
    parser.add_argument("--install-dir", type=Path)
    parser.add_argument("--mcp-url", default=os.environ.get("FERROSA_MEMORY_MCP_URL", DEFAULT_MCP_URL))
    parser.add_argument(
        "--auth-header",
        default=os.environ.get("FERROSA_MEMORY_AUTH_HEADER"),
        help="Full Authorization header value (e.g. 'Basic <base64>') written to the hook env file.",
    )
    parser.add_argument("--mcp-user", default=os.environ.get("FERROSA_MEMORY_MCP_USER"))
    parser.add_argument("--mcp-password", default=os.environ.get("FERROSA_MEMORY_MCP_PASSWORD"))
    parser.add_argument(
        "--tenant-id",
        default=os.environ.get("FERROSA_MEMORY_TENANT_ID"),
        help="Per-install tenant UUID (from `ferrosa-memory provision-tenant`) written to the hook env "
        "as FERROSA_MEMORY_TENANT_ID. Must match the authenticated principal's tenant or ingests are dropped.",
    )
    parser.add_argument("--claude-settings", type=Path)
    parser.add_argument("--goose-config", type=Path)
    parser.add_argument("--hermes-config", type=Path)
    parser.add_argument(
        "--hermes-plugin-src",
        type=Path,
        help="Path to the ferrosa-hermes MemoryProvider plugin source directory "
        "(default: the ferrosa-hermes/plugin sibling checkout).",
    )
    parser.add_argument("--codex-hooks", type=Path)
    parser.add_argument("--no-apply-config", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--verify", action="store_true")
    parser.add_argument(
        "--skip-auth-check",
        action="store_true",
        help="Skip the MCP auth-consistency preflight (probe endpoint + match against configured creds).",
    )
    args = parser.parse_args(argv)

    home = (args.home or Path.home()).expanduser()
    install_dir = (args.install_dir or home / ".config" / "ferrosa-memory" / "hooks").expanduser()
    claude_settings = (args.claude_settings or home / ".claude" / "settings.json").expanduser()
    goose_config = (args.goose_config or home / ".config" / "goose" / "config.yaml").expanduser()
    hermes_config = (args.hermes_config or home / ".hermes" / "config.yaml").expanduser()
    codex_hooks = (args.codex_hooks or home / ".codex" / "hooks.json").expanduser()
    pi_extensions = home / ".pi" / "agent" / "extensions"

    root = repo_root()
    hook_path = root / "scripts" / "hooks" / "ferrosa-memory-turn-hook.py"
    if not hook_path.exists():
        raise SystemExit(f"missing hook helper: {hook_path}")

    if args.auth_header is not None:
        try:
            args.auth_header = validate_auth_header(args.auth_header)
        except ValueError as exc:
            log(f"invalid --auth-header: {exc}")
            return 2

    if not args.skip_auth_check:
        required = probe_auth_required(args.mcp_url)
        if required is None:
            log(
                f"WARNING: could not reach {args.mcp_url} to probe its auth requirement; "
                "skipping consistency check (pass --skip-auth-check to silence)"
            )
        elif (err := auth_consistency_error(required, args.auth_header, args.mcp_user, args.mcp_password)):
            log(f"auth consistency check FAILED: {err}")
            log("Refusing to install inconsistent hooks. Re-run with --skip-auth-check to override.")
            return 3
        else:
            configured = "yes" if has_usable_auth(args.auth_header, args.mcp_user, args.mcp_password) else "no"
            log(f"auth consistency OK: server_requires_auth={required}, credentials_configured={configured}")

    detected_harnesses = detect_harnesses(home)
    harnesses = selected_harnesses(args.harness, home)
    log(f"harnesses: {', '.join(harnesses)}")
    wrappers = create_wrappers(
        install_dir,
        hook_path,
        args.mcp_url,
        harnesses,
        auth_header=args.auth_header,
        mcp_user=args.mcp_user,
        mcp_password=args.mcp_password,
        tenant_id=args.tenant_id,
    )
    write_snippets(install_dir, wrappers)

    outcomes: dict[str, dict[str, object]] = {}
    for harness in harnesses:
        selection = "auto" if args.harness == "auto" else "explicit"
        detected = harness in detected_harnesses
        outcomes[harness] = (
            hermes_outcome(detected, selection)
            if harness == "hermes"
            else harness_outcome(detected, selection)
        )

    if args.no_apply_config:
        for harness, outcome in outcomes.items():
            skipped = "Skipped because --no-apply-config was set"
            outcome["hook_registration"] = registration_result("skipped", skipped)
            outcome["mcp_registration"] = registration_result("skipped", skipped)
            if harness == "hermes":
                for _, key in HERMES_WIRING_SURFACES:
                    outcome[key] = registration_result("skipped", skipped)
            outcome["required_action"] = "Re-run without --no-apply-config to register harness configuration."
    else:
        for harness, outcome in outcomes.items():
            try:
                if harness == "claude":
                    hooks, mcp = configure_claude(
                        claude_settings,
                        wrappers[harness],
                        args.mcp_url,
                        args.dry_run,
                        auth_header=args.auth_header,
                        mcp_user=args.mcp_user,
                        mcp_password=args.mcp_password,
                    )
                    outcome["hook_registration"] = hooks
                    outcome["mcp_registration"] = mcp
                elif harness == "goose":
                    outcome["hook_registration"] = registration_result(
                        "unsupported",
                        "Goose exposes MCP extensions but no lifecycle hook configuration surface.",
                    )
                    outcome["mcp_registration"] = patch_goose(
                        goose_config,
                        args.mcp_url,
                        args.dry_run,
                        auth_header=args.auth_header,
                        mcp_user=args.mcp_user,
                        mcp_password=args.mcp_password,
                    )
                    outcome["required_action"] = (
                        "Goose lifecycle hooks are not configurable; use the registered MCP extension."
                    )
                elif harness == "codex":
                    outcome["hook_registration"] = legacy_registration(
                        patch_codex(codex_hooks, wrappers[harness], args.dry_run)
                    )
                    outcome["mcp_registration"] = registration_result(
                        "not_configured",
                        "This installer does not manage Codex MCP registration.",
                    )
                    outcome["required_action"] = "Register the Ferrosa Memory MCP server with Codex separately."
                elif harness == "hermes":
                    hermes = configure_hermes(
                        hermes_config,
                        hermes_config.parent,
                        install_dir,
                        wrappers[harness],
                        args.mcp_url,
                        skills_dir=hermes_skills_dir(),
                        dry_run=args.dry_run,
                        plugin_src=args.hermes_plugin_src,
                        auth_header=args.auth_header,
                        mcp_user=args.mcp_user,
                        mcp_password=args.mcp_password,
                    )
                    outcome["hermes_layout"] = hermes["layout"]
                    outcome["provider_registration"] = hermes["provider_registration"]
                    outcome["hook_registration"] = hermes["hook_registration"]
                    outcome["memory_provider_registration"] = hermes["memory_provider_registration"]
                    outcome["skills_registration"] = hermes["skills_registration"]
                    outcome["mcp_registration"] = hermes["mcp_registration"]
                    outcome["config_backup"] = hermes["config_backup"]
                    outcome["required_action"] = hermes["required_action"]
                elif harness == "pi":
                    outcome["hook_registration"] = legacy_registration(
                        install_pi_extension(wrappers[harness], args.dry_run, extensions_dir=pi_extensions)
                    )
                    outcome["mcp_registration"] = registration_result(
                        "not_configured",
                        "This installer does not manage Pi MCP registration.",
                    )
                    outcome["required_action"] = "Register the Ferrosa Memory MCP server with Pi separately."
                else:
                    outcome["hook_registration"] = registration_result(
                        "not_applicable", "Generic wrappers were created without a harness config target."
                    )
                    outcome["mcp_registration"] = registration_result(
                        "not_applicable", "Generic mode has no MCP configuration target."
                    )
                    outcome["required_action"] = "Install a supported harness and rerun with --harness auto."
            except (OSError, ValueError, json.JSONDecodeError) as exc:
                message = f"{harness} configuration failed: {exc}"
                outcome["hook_registration"] = registration_result("error", message, error=str(exc))
                outcome["mcp_registration"] = registration_result("error", message, error=str(exc))
                if harness == "hermes":
                    for _, key in HERMES_WIRING_SURFACES:
                        outcome[key] = registration_result("error", message, error=str(exc))
                outcome["required_action"] = "Repair the harness configuration file, then rerun the installer."
                outcome["error"] = str(exc)

    manifest = {
        "install_dir": str(install_dir),
        "mcp_url": args.mcp_url,
        "detected_harnesses": detected_harnesses,
        "installed_harnesses": harnesses,
        "wrappers": wrappers,
        "harness_outcomes": outcomes,
    }
    manifest_path = install_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")

    for harness, outcome in outcomes.items():
        hooks = outcome["hook_registration"]
        mcp = outcome["mcp_registration"]
        assert isinstance(hooks, dict)
        assert isinstance(mcp, dict)
        log(f"{harness}: hooks={hooks['status']}; mcp={mcp['status']}")
        if harness == "hermes":
            for label, key in HERMES_WIRING_SURFACES:
                entry = outcome[key]
                assert isinstance(entry, dict)
                log(f"hermes: {label}={entry['status']}")
        if outcome["required_action"]:
            log(f"{harness}: required action: {outcome['required_action']}")
    if args.verify:
        verification_failed = False
        for harness, commands in wrappers.items():
            for mode, command in (
                ("session-start", commands["session_start"]),
                ("recall", commands["recall"]),
                ("ingest", commands["ingest_turn"]),
            ):
                verification = verify_wrapper(command, mode)
                log(f"{harness} {mode} verification: {verification}")
                verification_failed |= "FAILED" in verification
        if verification_failed:
            log("hook verification failed; refusing to report a usable memory integration")
            return 4
    log(f"wrote manifest: {manifest_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
