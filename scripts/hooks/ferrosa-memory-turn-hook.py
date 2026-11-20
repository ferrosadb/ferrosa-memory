#!/usr/bin/env python3
"""Ferrosa Memory lifecycle hook helper for Codex, Claude, and Hermes.

The hook is intentionally best-effort: failures are logged to stderr and the
agent turn continues. Use `recall` for pre-turn context injection and
`ingest-turn` for opt-in turn artifact capture.

Correctness: Correct when lifecycle events keep agent turns running, recall
context is compact and human-usable, and ingestion preserves enough turn
evidence for later search.
Last revised: 2026-08-20
Last changed: Recall uses focused query + heuristic decomposition instead of
full prompt; ingest creates a project entity and learned_in edge so the
knowledge graph has workspace structure for fusion workspace_weight to boost.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from typing import Any


DEFAULT_URL = "http://127.0.0.1:18765/mcp"
# Dev-only last-resort tenant. Real installs get a UNIQUE per-install tenant
# from `ferrosa-memory provision-tenant`, which the hook installer writes to
# FERROSA_MEMORY_TENANT_ID. The server derives a request's tenant from the
# authenticated principal and rejects a mismatched client tenant, so a wrong
# hardcoded default silently drops every ingest — hence the loud warning when
# this fallback fires (idea + tests from bulghur's PR #112, reframed here as
# per-install provisioning rather than a single shared tenant).
DEFAULT_TENANT_ID = "9a5f8fbf-d842-4d30-8ea5-1aa931e618a8"
DEFAULT_SESSION_ID = "00000000-0000-0000-0000-000000000000"
RAW_CONTEXT_LINE = re.compile(r"^(?P<prefix>[A-Za-z_]+)\[\d+\]:\s*(?P<payload>\{.*\})$")
RAW_CONTEXT_ANY_LINE = re.compile(r"^(?P<prefix>[A-Za-z_]+)\[\d+\]:\s*(?P<payload>.*)$")
RAW_CONTEXT_PREFIX = re.compile(r"^[A-Za-z_]+\[\d+\]:")
TOKEN_RE = re.compile(r"[A-Za-z][A-Za-z0-9_-]{2,}")
QUERY_STOPWORDS = {
    "about",
    "after",
    "again",
    "also",
    "and",
    "are",
    "because",
    "been",
    "before",
    "better",
    "but",
    "can",
    "did",
    "does",
    "doing",
    "done",
    "for",
    "from",
    "get",
    "had",
    "has",
    "have",
    "how",
    "into",
    "its",
    "just",
    "let",
    "like",
    "now",
    "our",
    "out",
    "should",
    "that",
    "the",
    "then",
    "there",
    "these",
    "this",
    "those",
    "through",
    "was",
    "were",
    "what",
    "when",
    "where",
    "with",
    "would",
    "you",
    "your",
}


def eprint(message: str) -> None:
    print(f"[ferrosa-memory-hook] {message}", file=sys.stderr)


def read_payload() -> dict[str, Any]:
    try:
        raw = sys.stdin.read()
        if not raw.strip():
            return {}
        parsed = json.loads(raw)
        return parsed if isinstance(parsed, dict) else {}
    except Exception as exc:
        eprint(f"invalid hook payload: {exc}")
        return {}


def env_auth_header() -> str | None:
    header = os.environ.get("FERROSA_MEMORY_AUTH_HEADER")
    if header:
        return header
    token = os.environ.get("FERROSA_MEMORY_MCP_AUTH")
    if token:
        return token if token.lower().startswith("basic ") else f"Basic {token}"
    user = os.environ.get("FERROSA_MEMORY_MCP_USER")
    password = os.environ.get("FERROSA_MEMORY_MCP_PASSWORD")
    if user and password:
        encoded = base64.b64encode(f"{user}:{password}".encode()).decode()
        return f"Basic {encoded}"
    return None


def env_bool(name: str, default: bool) -> bool:
    value = os.environ.get(name)
    if value is None:
        return default
    return value.strip().lower() in {"1", "true", "yes", "on"}


def env_float(name: str, default: float) -> float:
    value = os.environ.get(name)
    if value is None:
        return default
    try:
        return float(value)
    except ValueError:
        eprint(f"invalid {name}={value!r}; using {default}")
        return default


def env_csv(name: str, default: set[str]) -> set[str]:
    value = os.environ.get(name)
    if value is None:
        return set(default)
    return parse_csv_set(value, default)


def parse_csv_set(value: str, default: set[str]) -> set[str]:
    parsed = {item.strip().lower() for item in value.split(",") if item.strip()}
    return parsed or set(default)


def extract_focus_query(prompt: str, max_chars: int = 200) -> str:
    """Extract a focused retrieval query from a full user prompt.

    Instead of passing the entire prompt (often 500+ chars of task context)
    as the search query, extract the most signal-dense portion: the first
    sentence or clause, truncated. This matches entity names better because
    entities are typically short descriptive strings like "Cancel Safety
    Design Spec" or "RRD materialization streaming boundary", not long
    multi-clause paragraphs.
    """
    if not prompt:
        return ""
    # Take the first sentence/clause boundary
    for separator in (". ", "\n", "; ", ", "):
        idx = prompt.find(separator)
        if 0 < idx < max_chars:
            return prompt[:idx].strip()[:max_chars]
    return prompt[:max_chars].strip()


def query_terms(text: str) -> set[str]:
    return {token.lower() for token in TOKEN_RE.findall(text) if token.lower() not in QUERY_STOPWORDS}


def query_overlap_count(prompt_terms: set[str], text: str) -> int:
    if not prompt_terms:
        return 0
    return len(prompt_terms & query_terms(text))


class McpClient:
    def __init__(self, url: str, timeout: float) -> None:
        self.url = url
        self.timeout = timeout
        self.next_id = 1
        self.auth_header = env_auth_header()

    def request(self, method: str, params: dict[str, Any] | None = None) -> Any:
        body = {
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": method,
            "params": params or {},
        }
        self.next_id += 1
        data = json.dumps(body).encode()
        req = urllib.request.Request(
            self.url,
            data=data,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        if self.auth_header:
            req.add_header("Authorization", self.auth_header)
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            parsed = json.loads(resp.read().decode())
        if "error" in parsed:
            raise RuntimeError(parsed["error"])
        return parsed.get("result")

    def initialize(self) -> None:
        self.request(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "ferrosa-memory-turn-hook", "version": "0.1"},
            },
        )

    def call_tool(self, name: str, arguments: dict[str, Any]) -> Any:
        return self.request("tools/call", {"name": name, "arguments": arguments})


def extract_prompt(payload: dict[str, Any]) -> str:
    for key in ("prompt", "user_prompt", "user_message", "message"):
        value = payload.get(key)
        if isinstance(value, str) and value.strip():
            return value.strip()
    extra = payload.get("extra")
    if isinstance(extra, dict):
        for key in ("user_message", "prompt", "message"):
            value = extra.get(key)
            if isinstance(value, str) and value.strip():
                return value.strip()
    return ""


def extract_response(payload: dict[str, Any]) -> str:
    for key in ("assistant_response", "response", "final_response", "last_assistant_message"):
        value = payload.get(key)
        if isinstance(value, str) and value.strip():
            return value.strip()
    extra = payload.get("extra")
    if isinstance(extra, dict):
        for key in ("assistant_response", "response", "final_response"):
            value = extra.get(key)
            if isinstance(value, str) and value.strip():
                return value.strip()
    return ""


def compact_text(value: Any, limit: int = 4000) -> str:
    if value is None:
        return ""
    if isinstance(value, str):
        return value.strip()[:limit]
    try:
        return json.dumps(value, ensure_ascii=False, sort_keys=True)[:limit]
    except Exception:
        return str(value)[:limit]


def object_content(obj: dict[str, Any]) -> str:
    for key in ("content", "text", "output", "result", "message", "args", "arguments"):
        value = obj.get(key)
        if isinstance(value, str) and value.strip():
            return value.strip()
        if isinstance(value, (dict, list)):
            return compact_text(value)
    return compact_text(obj)


def artifact_from_object(obj: Any, source: str) -> dict[str, str] | None:
    if not isinstance(obj, dict):
        text = compact_text(obj)
        return {"source": source, "name": source, "content": text} if text else None
    role = obj.get("role") or obj.get("type") or obj.get("kind") or obj.get("event")
    name = obj.get("name") or obj.get("tool_name") or obj.get("function") or role or source
    content = object_content(obj)
    if not content:
        return None
    return {
        "source": source,
        "name": str(name)[:128],
        "role": str(role or "tool")[:64],
        "content": content[:4000],
    }


def append_artifacts(value: Any, source: str, out: list[dict[str, str]], limit: int = 20) -> None:
    if len(out) >= limit:
        return
    if isinstance(value, list):
        for item in value:
            append_artifacts(item, source, out, limit)
            if len(out) >= limit:
                return
    else:
        artifact = artifact_from_object(value, source)
        if artifact:
            out.append(artifact)


def extract_tool_artifacts(payload: dict[str, Any]) -> list[dict[str, str]]:
    artifacts: list[dict[str, str]] = []
    for key in (
        "tool_calls",
        "tool_results",
        "tool_outputs",
        "tool_uses",
        "function_calls",
        "function_results",
        "events",
    ):
        if key in payload:
            append_artifacts(payload[key], key, artifacts)
    extra = payload.get("extra")
    if isinstance(extra, dict):
        for key in ("tool_calls", "tool_results", "tool_outputs", "events"):
            if key in extra:
                append_artifacts(extra[key], f"extra.{key}", artifacts)
    return artifacts[:20]


def transcript_tail(payload: dict[str, Any]) -> tuple[str, str, list[dict[str, str]]]:
    path = payload.get("transcript_path")
    if not isinstance(path, str) or not path:
        return "", "", []
    transcript = Path(path).expanduser()
    if not transcript.exists() or transcript.stat().st_size > 20_000_000:
        return "", "", []
    user = ""
    assistant = ""
    artifacts: list[dict[str, str]] = []
    try:
        lines = transcript.read_text(errors="ignore").splitlines()[-200:]
        for line in lines:
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(obj, dict):
                continue
            text = json.dumps(obj, ensure_ascii=False)
            role = obj.get("role") or obj.get("type") or obj.get("message", {}).get("role")
            codex_payload = obj.get("payload")
            if isinstance(codex_payload, dict):
                codex_role = codex_payload.get("role")
                codex_text = " ".join(content_texts(codex_payload.get("content"))).strip()
                if codex_role == "user" and codex_text:
                    user = codex_text[:4000]
                elif codex_role == "assistant" and codex_text:
                    assistant = codex_text[:4000]
                elif codex_payload.get("type") == "user_message":
                    message = codex_payload.get("message")
                    if isinstance(message, str) and message.strip():
                        user = message.strip()[:4000]
                elif codex_payload.get("type") == "agent_message" and not assistant:
                    message = codex_payload.get("message")
                    if isinstance(message, str) and message.strip():
                        assistant = message.strip()[:4000]
            if role == "user" and not user:
                user = text[:4000]
            elif role == "assistant" and not assistant:
                assistant = text[:4000]
            role_text = str(role or "").lower()
            if (
                "tool" in role_text
                or "function" in role_text
                or obj.get("tool_call_id")
                or obj.get("tool_name")
            ):
                append_artifacts(obj, "transcript", artifacts)
        return user, assistant, artifacts[:20]
    except Exception as exc:
        eprint(f"transcript read failed: {exc}")
        return "", "", []


def cwd_from_payload(payload: dict[str, Any]) -> str:
    value = payload.get("cwd") or payload.get("workspace") or os.getcwd()
    return str(value)


def first_string(payload: dict[str, Any], keys: tuple[str, ...]) -> str:
    for key in keys:
        value = payload.get(key)
        if isinstance(value, str) and value.strip():
            return value.strip()
    extra = payload.get("extra")
    if isinstance(extra, dict):
        for key in keys:
            value = extra.get(key)
            if isinstance(value, str) and value.strip():
                return value.strip()
    return ""


def agent_session_id(payload: dict[str, Any]) -> str:
    return (
        first_string(
            payload,
            (
                "session_id",
                "transcript_path",
                "conversation_id",
                "thread_id",
                "run_id",
                "codex_thread_id",
                "claude_session_id",
            ),
        )
        or os.environ.get("FERROSA_MEMORY_AGENT_SESSION_ID", "").strip()
        or os.environ.get("CLAUDE_CODE_SESSION_ID", "").strip()
        or os.environ.get("CODEX_THREAD_ID", "").strip()
    )


def configure_session_start(client: McpClient, payload: dict[str, Any], args: argparse.Namespace) -> str:
    cwd = cwd_from_payload(payload)
    agent = getattr(args, "harness", "generic")
    metadata = {
        "agent": agent,
        "workspace": cwd,
        "cwd": cwd,
    }
    external = agent_session_id(payload) or f"workspace:{cwd}"
    metadata["agent_session_id"] = external
    metadata["session_id"] = str(
        uuid.uuid5(uuid.NAMESPACE_URL, f"ferrosa-memory:agent-session:v1:{agent}:{cwd}:{external}")
    )
    result = client.call_tool("configure", {"session_start": metadata})
    blocks = content_blocks(result)
    for block in blocks:
        try:
            parsed = json.loads(block)
        except json.JSONDecodeError:
            continue
        sid = parsed.get("session_id")
        if isinstance(sid, str) and sid:
            return sid
    return ""


def current_fmem_session_id(client: McpClient) -> str:
    result = client.call_tool("configure", {})
    blocks = content_blocks(result)
    for block in blocks:
        try:
            parsed = json.loads(block)
        except json.JSONDecodeError:
            continue
        sid = parsed.get("session_id")
        if isinstance(sid, str) and sid:
            return sid
    return DEFAULT_SESSION_ID


def fmem_session_id_for_payload(client: McpClient, payload: dict[str, Any], args: argparse.Namespace) -> str:
    configured = configure_session_start(client, payload, args)
    if configured:
        return configured
    return current_fmem_session_id(client)


def stable_turn_id(payload: dict[str, Any], harness: str, prompt: str, response: str) -> str:
    for key in ("turn_id", "tool_use_id"):
        value = payload.get(key)
        if isinstance(value, str) and value:
            return value
    digest = hashlib.sha256(
        "\n".join(
            [
                harness,
                str(payload.get("session_id") or ""),
                cwd_from_payload(payload),
                prompt[:1000],
                response[:1000],
            ]
        ).encode()
    ).hexdigest()
    return digest[:32]


# ── capture announcement ─────────────────────────────────────────────────────
# What this turn is about to write to memory is announced BEFORE it is written,
# and the operator can stop it. Two rules are load-bearing:
#
#   * capture requires a notice. The ingest path refuses to write unless the
#     announce step delivered one for this exact turn, so nothing is ever
#     captured that the operator was not told about.
#   * a hook failure never blocks the session. Announcing is best effort: every
#     failing path says why on stderr and exits 0.
#
# The installed wrapper runs the announce step immediately before the ingest
# step with the same payload, and both derive the turn key from that payload,
# so the notice is about the turn that is written -- not about another one.

NOTICE_DIRNAME = "capture-announce"
NO_CAPTURE_FILENAME = "NO_CAPTURE"
NOTICE_TTL_SECONDS = 3600
CAPTURE_OFF_VALUES = frozenset({"off", "0", "false", "no", "disabled"})


def hook_dir(args: argparse.Namespace) -> Path:
    """Where the installed hooks keep their state.

    ``install-agent-hooks.py`` writes FERROSA_MEMORY_HOOK_DIR into the hook env:
    the directory holding the wrappers, that env file, the stop switch and the
    capture notices. ``--hook-dir`` overrides it, which is what tests use.
    """
    override = getattr(args, "hook_dir", None)
    if override:
        return Path(str(override)).expanduser()
    from_env = os.environ.get("FERROSA_MEMORY_HOOK_DIR")
    if from_env:
        return Path(from_env).expanduser()
    return Path.home() / ".config" / "ferrosa-memory" / "hooks"


def stop_switch_path(args: argparse.Namespace) -> Path:
    """The file whose presence stops every future capture for this install."""
    return hook_dir(args) / NO_CAPTURE_FILENAME


def capture_disabled(args: argparse.Namespace) -> str | None:
    """Why capture is off, or ``None`` when it is on.

    Either switch stops it: ``FERROSA_MEMORY_CAPTURE=off`` in the hook env, or
    the NO_CAPTURE file beside the wrappers. Both are named in the notice, so
    the operator never has to look anything up.
    """
    value = (os.environ.get("FERROSA_MEMORY_CAPTURE") or "").strip().lower()
    if value in CAPTURE_OFF_VALUES:
        return f"FERROSA_MEMORY_CAPTURE={value}"
    switch = stop_switch_path(args)
    if switch.exists():
        return f"{switch} exists"
    return None


def turn_material(payload: dict[str, Any]) -> tuple[str, str, list[dict[str, str]]]:
    """Exactly the material ``ingest_turn`` writes, extracted once.

    The announce step and the ingest step both call this on the same payload.
    That is what makes the notice a statement about the turn that IS written
    rather than about a turn that was, and it keeps one definition of what a
    turn contains instead of two that drift.
    """
    prompt = extract_prompt(payload)
    response = extract_response(payload)
    artifacts = extract_tool_artifacts(payload)
    if not prompt and not response:
        prompt, response, transcript_artifacts = transcript_tail(payload)
        artifacts.extend(transcript_artifacts)
    return prompt, response, artifacts


def _size(chars: int) -> str:
    if chars >= 1024:
        return f"{chars / 1024:.1f} kB"
    return f"{chars} B"


def describe_material(prompt: str, response: str, artifacts: list[dict[str, str]]) -> str:
    parts = []
    if prompt:
        parts.append(f"the prompt ({_size(len(prompt))})")
    if response:
        parts.append(f"the reply ({_size(len(response))})")
    if artifacts:
        parts.append(f"{len(artifacts)} tool artifact(s)")
    return ", ".join(parts) or "nothing"


def notice_path(args: argparse.Namespace, key: str) -> Path:
    return hook_dir(args) / NOTICE_DIRNAME / f"{key}.json"


def prune_notices(args: argparse.Namespace) -> None:
    """Drop notices whose capture never arrived.

    A notice is consumed by the capture it announced. Anything past the TTL is
    a turn that never ended -- a killed harness, a crash -- and keeping it would
    let a later turn be captured on a stale announcement.
    """
    directory = hook_dir(args) / NOTICE_DIRNAME
    if not directory.is_dir():
        return
    cutoff = time.time() - NOTICE_TTL_SECONDS
    for stale in directory.glob("*.json"):
        try:
            if stale.stat().st_mtime < cutoff:
                stale.unlink()
        except OSError:
            continue


def announce_turn(payload: dict[str, Any], args: argparse.Namespace) -> str | None:
    """Say what this turn will write, and leave the notice the ingest requires.

    Returns the turn key it announced. ``None`` means no capture was authorised
    -- nothing to capture, or ``--preview`` asked to see the material without
    writing anything at all.
    """
    prompt, response, artifacts = turn_material(payload)
    if not prompt and not response:
        return None
    key = stable_turn_id(payload, args.harness, prompt, response)

    disabled = capture_disabled(args)
    if disabled and not getattr(args, "preview", False):
        # Announcing a capture that the switch will refuse is a notice that
        # lies. Say what is true instead, and authorise nothing.
        eprint(
            f"memory capture is off ({disabled}); nothing will be written for this turn. "
            "Remove the switch to resume."
        )
        return None

    if getattr(args, "preview", False):
        preview = "\n\n".join(
            part
            for part in (
                f"User: {prompt}" if prompt else "",
                f"Assistant: {response}" if response else "",
            )
            if part
        )
        eprint(f"preview of turn {key}: {describe_material(prompt, response, artifacts)}")
        eprint(preview[:2000])
        eprint("preview only: nothing was written and nothing is authorised.")
        return None

    directory = hook_dir(args) / NOTICE_DIRNAME
    directory.mkdir(parents=True, exist_ok=True)
    prune_notices(args)
    notice = {
        "announced_at_ms": int(time.time() * 1000),
        "harness": args.harness,
        "event": payload.get("hook_event_name") or args.event,
        "session_id": payload.get("session_id") or "",
        "cwd": cwd_from_payload(payload),
        "prompt_chars": len(prompt),
        "response_chars": len(response),
        "artifacts": len(artifacts),
    }
    target = notice_path(args, key)
    staged = target.with_suffix(".tmp")
    staged.write_text(json.dumps(notice, indent=2) + "\n")
    staged.replace(target)
    eprint(f"about to capture this turn to memory: {describe_material(prompt, response, artifacts)}, turn {key}.")
    eprint(
        f"stop it: touch {stop_switch_path(args)}  "
        "(or set FERROSA_MEMORY_CAPTURE=off in the hook env); without this notice the turn is not captured at all."
    )
    return key


def notice_pending(args: argparse.Namespace, key: str) -> bool:
    return notice_path(args, key).is_file()


def consume_notice(args: argparse.Namespace, key: str) -> None:
    """A notice authorises one write, once."""
    try:
        notice_path(args, key).unlink()
    except OSError:
        pass


def capture_gate(args: argparse.Namespace, payload: dict[str, Any]) -> tuple[bool, str]:
    """Whether this turn may be written to memory, and why not when it may not.

    The only way through: something to capture, capture not stopped, and a
    delivered notice for this exact turn. A hook never captures anything the
    operator was not told about, so a missing notice is a refusal and not a
    silent capture.
    """
    prompt, response, _artifacts = turn_material(payload)
    if not prompt and not response:
        return False, "nothing to capture"
    disabled = capture_disabled(args)
    if disabled:
        return False, f"capture is off ({disabled}); nothing was written. Remove the switch to resume."
    key = stable_turn_id(payload, args.harness, prompt, response)
    if not notice_pending(args, key):
        return False, (
            "no announcement was delivered for this turn, so nothing was written. "
            "The installed wrapper runs the announce step first; a hook run by hand "
            "must run --mode announce before --mode ingest-turn."
        )
    consume_notice(args, key)
    return True, key


def note_imminent_capture(args: argparse.Namespace, payload: dict[str, Any]) -> None:
    """The heads-up the operator gets while the turn is still running.

    Without it the only notice would arrive as the turn ends, and the stop
    switch would be unreachable in time. Never blocks a session, never raises.
    """
    if not getattr(args, "notice", True):
        return
    try:
        disabled = capture_disabled(args)
        if disabled:
            eprint(f"memory capture is off ({disabled}); nothing from this turn will be written.")
            return
        prompt, _response, _artifacts = turn_material(payload)
        so_far = f" (the prompt is {_size(len(prompt))} so far)" if prompt else ""
        eprint(
            f"this turn will be captured to memory when it ends{so_far}; "
            f"stop it with: touch {stop_switch_path(args)} (or FERROSA_MEMORY_CAPTURE=off)."
        )
    except Exception as exc:  # a notice must never be what breaks a session
        eprint(f"could not report the capture notice: {exc}")


def content_blocks(result: Any) -> list[str]:
    blocks = []
    if isinstance(result, dict):
        for block in result.get("content", []) or []:
            if isinstance(block, dict) and block.get("type") == "text":
                text = block.get("text")
                if isinstance(text, str) and text.strip():
                    blocks.append(text.strip())
    return blocks


def clean_recall_text(value: str) -> str:
    return "\n".join(
        line for line in value.strip().splitlines() if not RAW_CONTEXT_PREFIX.match(line.strip())
    ).strip()


def content_texts(value: Any) -> list[str]:
    texts: list[str] = []
    if isinstance(value, str) and value.strip():
        cleaned = clean_recall_text(value)
        if cleaned:
            texts.append(cleaned)
    elif isinstance(value, dict):
        for key in ("text", "content", "stdout", "stderr"):
            text = value.get(key)
            if isinstance(text, str) and text.strip():
                cleaned = clean_recall_text(text)
                if cleaned:
                    texts.append(cleaned)
        for key in ("message", "toolUseResult"):
            texts.extend(content_texts(value.get(key)))
    elif isinstance(value, list):
        for item in value:
            texts.extend(content_texts(item))
    return texts


def transcript_entry_text(prefix: str, entry: dict[str, Any]) -> str:
    message = entry.get("message")
    role = prefix
    if isinstance(message, dict) and isinstance(message.get("role"), str):
        role = message["role"]

    content = message.get("content") if isinstance(message, dict) else None
    texts = content_texts(content)
    if not texts:
        texts = content_texts(entry.get("toolUseResult"))
    if not texts:
        return ""

    label = "Assistant" if role == "assistant" else "User"
    if role == "user" and isinstance(content, list):
        if any(isinstance(item, dict) and item.get("type") == "tool_result" for item in content):
            label = "Tool result"
    return f"{label}: {' '.join(texts)[:1200]}"


def compact_raw_context_segment(text: str) -> list[str]:
    pieces: list[str] = []
    for line in text.splitlines():
        stripped = line.strip()
        match = RAW_CONTEXT_LINE.match(stripped)
        if match:
            try:
                entry = json.loads(match.group("payload"))
            except json.JSONDecodeError:
                continue
            if isinstance(entry, dict):
                rendered = transcript_entry_text(match.group("prefix"), entry)
                if rendered:
                    pieces.append(rendered)
            continue

        plain_match = RAW_CONTEXT_ANY_LINE.match(stripped)
        if not plain_match:
            continue
        payload = plain_match.group("payload").strip()
        if not payload:
            continue
        prefix = plain_match.group("prefix").lower()
        label = "Assistant" if prefix == "assistant" else "User"
        if "tool" in prefix:
            label = "Tool result"
        pieces.append(f"{label}: {payload[:1200]}")
    return pieces


def compact_result_content(content: str) -> list[str]:
    compacted = compact_raw_context_segment(content)
    if compacted:
        return compacted
    if any(RAW_CONTEXT_PREFIX.match(line.strip()) for line in content.splitlines()):
        return []
    return [content.strip()] if content.strip() else []


def result_memory_kind(result: dict[str, Any]) -> str:
    kind = result.get("memory_kind")
    if isinstance(kind, str) and kind.strip():
        return kind.strip().lower()
    result_type = result.get("result_type")
    source = result.get("source")
    if result_type == "context_segment" or source in {"context_bm25", "context_ann", "fold_ann"}:
        return "episodic"
    if result_type == "document_chunk":
        return "semantic"
    return "semantic"


def label_memory_piece(kind: str, text: str) -> str:
    labels = {
        "episodic": "Episodic memory",
        "procedural": "Procedural memory",
        "semantic": "Semantic memory",
    }
    return f"{labels.get(kind, 'Memory')}: {text}"


def result_score(result: dict[str, Any]) -> float | None:
    score = result.get("score")
    if isinstance(score, (int, float)):
        return float(score)
    if isinstance(score, str):
        try:
            return float(score)
        except ValueError:
            return None
    return None


def judge_score(value: Any) -> float | None:
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, str):
        try:
            return float(value)
        except ValueError:
            return None
    return None


def reranker_judgments(parsed: dict[str, Any], min_judge_score: float) -> dict[str, bool]:
    reranker = parsed.get("reranker")
    if not isinstance(reranker, dict) or not reranker.get("applied"):
        return {}
    judged_ids = reranker.get("judged_ids")
    judge_scores = reranker.get("judge_scores")
    if not isinstance(judged_ids, list) or not isinstance(judge_scores, list):
        return {}

    judgments: dict[str, bool] = {}
    for result_id, score_value in zip(judged_ids, judge_scores):
        if not isinstance(result_id, str):
            continue
        score = judge_score(score_value)
        judgments[result_id] = score is not None and score >= min_judge_score
    return judgments


def triggered_intentions(parsed: dict[str, Any]) -> list[str]:
    triggered = parsed.get("triggered")
    if not isinstance(triggered, list):
        return []

    pieces: list[str] = []
    for item in triggered:
        if isinstance(item, dict):
            text = (
                item.get("description")
                or item.get("content")
                or item.get("context")
                or item.get("name")
                or item.get("id")
            )
            if isinstance(text, str) and text.strip():
                pieces.append(f"Intention: {text.strip()[:1200]}")
        elif isinstance(item, str) and item.strip():
            pieces.append(f"Intention: {item.strip()[:1200]}")
    return pieces


def compact_recall_block(
    text: str,
    min_score: float = 0.0,
    min_judge_score: float = 1.0,
    require_judgment: bool = True,
    include_hints: bool = False,
    allowed_kinds: set[str] | None = None,
) -> list[str]:
    """Extract only agent-useful context from a tool result text block."""
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        return [text] if text.strip() else []
    if not isinstance(parsed, dict):
        return [text] if text.strip() else []

    intention_pieces = triggered_intentions(parsed)
    if intention_pieces:
        return intention_pieces

    hints: list[str] = []
    for key in ("_hint", "hint"):
        value = parsed.get(key)
        if isinstance(value, str) and value.strip():
            hints.append(value.strip())

    judgments = reranker_judgments(parsed, min_judge_score)
    result_pieces: list[str] = []
    results = parsed.get("results")
    if isinstance(results, list):
        for result in results:
            if isinstance(result, dict):
                kind = result_memory_kind(result)
                if allowed_kinds is not None and kind not in allowed_kinds:
                    continue
                result_id = result.get("id")
                if judgments:
                    if not isinstance(result_id, str) or not judgments.get(result_id, False):
                        continue
                elif require_judgment:
                    continue
                score = result_score(result)
                if score is None and min_score > 0:
                    continue
                if score is not None and score < min_score:
                    continue
                content = result.get("content")
                if isinstance(content, str) and content.strip():
                    result_pieces.extend(
                        label_memory_piece(kind, piece) for piece in compact_result_content(content)
                    )

    if not result_pieces:
        return []
    if include_hints:
        return hints + result_pieces
    return result_pieces


def recall_blocks(
    result: Any,
    min_score: float = 0.0,
    min_judge_score: float = 1.0,
    require_judgment: bool = True,
    include_hints: bool = False,
    allowed_kinds: set[str] | None = None,
) -> list[str]:
    pieces: list[str] = []
    for block in content_blocks(result):
        pieces.extend(
            compact_recall_block(
                block,
                min_score=min_score,
                min_judge_score=min_judge_score,
                require_judgment=require_judgment,
                include_hints=include_hints,
                allowed_kinds=allowed_kinds,
            )
        )
    return pieces


def recall_context(client: McpClient, payload: dict[str, Any], args: argparse.Namespace) -> str:
    prompt = extract_prompt(payload)
    if not prompt:
        return ""
    cwd = cwd_from_payload(payload)
    session_id = fmem_session_id_for_payload(client, payload, args)
    min_score = max(0.0, args.min_score)
    min_judge_score = args.min_judge_score
    require_judgment = args.require_judgment
    include_hints = args.include_hints
    allowed_kinds = args.allowed_kinds
    min_query_terms = max(0, args.min_query_terms)
    prompt_terms = query_terms(prompt)
    pieces: list[str] = []

    def search_recall(
        scope: str,
        require_judgment_for_scope: bool,
        scope_min_score: float,
        scope_min_query_terms: int,
        allowed_kinds_for_scope: set[str] | None,
    ) -> list[str]:
        if allowed_kinds_for_scope is not None and not allowed_kinds_for_scope:
            return []
        search_args = {
            "session_id": session_id,
            "query": extract_focus_query(prompt),
            "query_decomposition": "heuristic",
            "limit": args.limit,
            "scope": scope,
            "cwd": cwd,
            "min_score": scope_min_score,
        }
        if allowed_kinds_for_scope is not None:
            search_args["memory_kinds"] = sorted(allowed_kinds_for_scope)
        search = client.call_tool(
            "hybrid_search",
            search_args,
        )
        search_pieces = recall_blocks(
            search,
            min_score=scope_min_score,
            min_judge_score=min_judge_score,
            require_judgment=require_judgment_for_scope,
            include_hints=include_hints,
            allowed_kinds=allowed_kinds_for_scope,
        )
        if scope_min_query_terms > 0:
            search_pieces = [
                piece
                for piece in search_pieces
                if query_overlap_count(prompt_terms, piece) >= scope_min_query_terms
            ]
        return search_pieces

    try:
        intentions = client.call_tool(
            "check_intentions",
            {"context": prompt[:2000], "repo": cwd},
        )
        pieces.extend(
            recall_blocks(
                intentions,
                min_score=min_score,
                min_judge_score=min_judge_score,
                require_judgment=False,
                include_hints=False,
                allowed_kinds=None,
            )
        )
    except Exception as exc:
        eprint(f"check_intentions failed: {exc}")
    try:
        # Session-local recall is already scoped to the current conversation,
        # so query overlap + score is a stronger guard than a small reranker set
        # that may abstain on single-result searches.
        search_pieces = search_recall(
            "session",
            require_judgment_for_scope=False,
            scope_min_score=min_score,
            scope_min_query_terms=min_query_terms,
            allowed_kinds_for_scope=allowed_kinds,
        )
        if not search_pieces:
            cross_session_kinds = {"procedural"}
            if getattr(args, "allow_cross_session_semantic", False):
                cross_session_kinds.add("semantic")
            if allowed_kinds is not None:
                cross_session_kinds &= allowed_kinds
            search_pieces = search_recall(
                "both",
                require_judgment_for_scope=require_judgment,
                scope_min_score=max(min_score, 0.35),
                scope_min_query_terms=max(min_query_terms, 3),
                allowed_kinds_for_scope=cross_session_kinds,
            )
        pieces.extend(search_pieces)
    except Exception as exc:
        eprint(f"hybrid_search failed: {exc}")
    if not pieces:
        return ""
    joined = "\n".join(pieces)
    return f"Ferrosa Memory context for cwd={cwd}:\n{joined[: args.max_context_chars]}"


def ingest_turn(client: McpClient, payload: dict[str, Any], args: argparse.Namespace) -> None:
    prompt, response, artifacts = turn_material(payload)
    if not prompt and not response:
        return
    cwd = cwd_from_payload(payload)
    session_id = fmem_session_id_for_payload(client, payload, args)
    turn_id = stable_turn_id(payload, args.harness, prompt, response)
    entity_id = str(uuid.uuid5(uuid.NAMESPACE_URL, f"ferrosa-memory-hook:{args.harness}:{session_id}:{turn_id}"))
    text = "\n\n".join(
        part
        for part in [
            f"User: {prompt}" if prompt else "",
            f"Assistant: {response}" if response else "",
            (
                "Tool artifacts:\n"
                + "\n".join(
                    f"- {artifact.get('name', 'tool')}: {artifact.get('content', '')[:1000]}"
                    for artifact in artifacts[:10]
                )
                if artifacts
                else ""
            ),
        ]
        if part
    )
    common_attrs = {
        "harness": args.harness,
        "hook_event_name": payload.get("hook_event_name") or args.event,
        "session_id": session_id,
        "turn_id": turn_id,
        "cwd": cwd,
        "workspace": cwd,
        "working_directory": cwd,
        "captured_at_ms": int(time.time() * 1000),
    }
    tenant_id = os.environ.get("FERROSA_MEMORY_TENANT_ID")
    if tenant_id is None:
        eprint(
            "warning: FERROSA_MEMORY_TENANT_ID not set; using dev fallback tenant "
            f"({DEFAULT_TENANT_ID}). Run `ferrosa-memory provision-tenant` and reinstall "
            "hooks (install-agent-hooks.py --tenant-id ...) so ingests aren't dropped "
            "for tenant mismatch."
        )
        tenant_id = DEFAULT_TENANT_ID
    try:
        # Create a project entity for the cwd so the knowledge graph has
        # workspace structure. This lets workspace_weight in fusion actually
        # boost entities from the same repo. The project entity is idempotent
        # (deterministic UUID from the cwd path), so repeated ingests from the
        # same repo update the same entity.
        project_id = str(uuid.uuid5(uuid.NAMESPACE_URL, f"ferrosa-memory-hook:project:{cwd}"))
        project_name = os.path.basename(cwd.rstrip("/")) or cwd
        client.call_tool(
            "ingest_entities",
            {
                "tenant_id": tenant_id,
                "entities": [
                    {
                        "id": project_id,
                        "name": project_name,
                        "entity_type": "project",
                        "context": f"Project workspace at {cwd}",
                        "confidence": 0.9,
                        "attrs": {
                            "cwd": cwd,
                            "workspace": cwd,
                            "project_path": cwd,
                        },
                    },
                    {
                        "id": entity_id,
                        "name": f"{args.harness} turn {turn_id}",
                        "entity_type": "turn",
                        "context": text[:16000],
                        "confidence": 0.7,
                        "attrs": common_attrs,
                    },
                ],
                "edges": [
                    {
                        "src_id": entity_id,
                        "dst_id": project_id,
                        "edge_type": "learned_in",
                        "weight": 0.9,
                        "metadata": {
                            "source": "ferrosa-memory-hook",
                            "harness": args.harness,
                        },
                    },
                ],
                "options": {
                    "embed_missing": False,
                    "on_conflict": "skip",
                    "strict_edges": True,
                },
            },
        )
    except Exception as exc:
        eprint(f"turn entity ingest failed: {exc}")

    if not env_bool("FERROSA_MEMORY_HOOK_CAPTURE_SEGMENTS", True):
        return
    messages: list[dict[str, Any]] = []
    turn_index = 0
    if prompt:
        messages.append(
            {
                "role": "user",
                "content": prompt[:131072],
                "turn_index": turn_index,
                "metadata": common_attrs,
            }
        )
        turn_index += 1
    if response:
        messages.append(
            {
                "role": "assistant",
                "content": response[:131072],
                "turn_index": turn_index,
                "metadata": common_attrs,
            }
        )
        turn_index += 1
    for artifact in artifacts[:10]:
        metadata = dict(common_attrs)
        metadata.update(
            {
                "tool_source": artifact.get("source", ""),
                "tool_name": artifact.get("name", ""),
                "tool_role": artifact.get("role", ""),
            }
        )
        messages.append(
            {
                "role": "tool",
                "content": artifact.get("content", "")[:131072],
                "turn_index": turn_index,
                "metadata": metadata,
            }
        )
        turn_index += 1
    if not messages:
        return
    try:
        client.call_tool(
            "ctx_ingest",
            {
                "session_id": session_id,
                "conversation_id": f"{args.harness}:{session_id}:{cwd}",
                "messages": messages,
                "embed_missing": env_bool("FERROSA_MEMORY_HOOK_EMBED_MISSING", False),
            },
        )
    except Exception as exc:
        eprint(f"context segment ingest failed: {exc}")


def emit_context(context: str, output_format: str, event: str) -> None:
    if not context:
        return
    if output_format == "hermes-json":
        print(json.dumps({"context": context}))
    elif output_format == "codex-json":
        print(
            json.dumps(
                {
                    "hookSpecificOutput": {
                        "hookEventName": event,
                        "additionalContext": context,
                    }
                }
            )
        )
    else:
        print(context)


def emit_session_start(session_id: str, output_format: str) -> None:
    """Emit only the output shape accepted by the active harness.

    The fmem session id is already persisted by ``configure``. Codex's
    SessionStart protocol does not accept arbitrary top-level fields, so the
    id must not be printed directly there.
    """
    if output_format == "hermes-json":
        print(json.dumps({"session_id": session_id}))
    elif output_format == "codex-json":
        print(
            json.dumps(
                {
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": "Ferrosa Memory session is ready.",
                    }
                }
            )
        )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--mode",
        choices=["session-start", "recall", "ingest-turn", "announce"],
        default="recall",
        help="'announce' says what the turn will write and leaves the notice that lets "
        "'ingest-turn' write it; run it immediately before every ingest.",
    )
    parser.add_argument(
        "--harness",
        choices=["codex", "claude", "hermes", "pi", "generic"],
        default="generic",
    )
    parser.add_argument("--event", default="")
    parser.add_argument(
        "--hook-dir",
        default=None,
        help="Directory holding the installed wrappers, the hook env and the capture stop "
        "switch (default: $FERROSA_MEMORY_HOOK_DIR, else ~/.config/ferrosa-memory/hooks).",
    )
    parser.add_argument(
        "--preview",
        action=argparse.BooleanOptionalAction,
        default=False,
        help="With --mode announce: print what this turn would write and write nothing, "
        "not even a notice -- so a preview can never authorise a capture.",
    )
    parser.add_argument(
        "--notice",
        action=argparse.BooleanOptionalAction,
        default=env_bool("FERROSA_MEMORY_NOTICE", True),
        help="Print the pre-turn capture heads-up in recall mode.",
    )
    parser.add_argument("--format", choices=["plain", "codex-json", "hermes-json"], default="plain")
    parser.add_argument("--mcp-url", default=os.environ.get("FERROSA_MEMORY_MCP_URL", DEFAULT_URL))
    parser.add_argument("--timeout", type=float, default=float(os.environ.get("FERROSA_MEMORY_HOOK_TIMEOUT", "8")))
    parser.add_argument("--limit", type=int, default=int(os.environ.get("FERROSA_MEMORY_HOOK_SEARCH_LIMIT", "5")))
    parser.add_argument("--min-score", type=float, default=env_float("FERROSA_MEMORY_HOOK_MIN_SCORE", 0.0))
    parser.add_argument(
        "--min-judge-score",
        type=float,
        default=env_float("FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE", 1.0),
    )
    parser.add_argument(
        "--require-judgment",
        action=argparse.BooleanOptionalAction,
        default=env_bool("FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT", True),
    )
    parser.add_argument(
        "--include-hints",
        action=argparse.BooleanOptionalAction,
        default=env_bool("FERROSA_MEMORY_HOOK_INCLUDE_HINTS", False),
    )
    parser.add_argument(
        "--min-query-terms",
        type=int,
        default=int(os.environ.get("FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS", "2")),
    )
    parser.add_argument(
        "--allowed-kinds",
        type=lambda value: parse_csv_set(value, {"episodic", "procedural", "semantic"}),
        default=env_csv(
            "FERROSA_MEMORY_HOOK_ALLOWED_KINDS",
            {"episodic", "procedural", "semantic"},
        ),
    )
    parser.add_argument(
        "--allow-cross-session-semantic",
        action=argparse.BooleanOptionalAction,
        default=env_bool("FERROSA_MEMORY_HOOK_ALLOW_CROSS_SESSION_SEMANTIC", False),
    )
    parser.add_argument("--max-context-chars", type=int, default=4000)
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    payload = read_payload()
    if args.mode == "announce":
        # Best effort by construction: failing to announce must never stop the
        # session, and must never be mistaken for authorising a capture.
        try:
            announce_turn(payload, args)
        except Exception as exc:  # a hook never blocks the session
            eprint(f"announce failed: {exc}")
        return 0
    if args.mode == "recall":
        note_imminent_capture(args, payload)
    if args.mode == "ingest-turn":
        # Gated before the server is touched: the gate is about consent, not
        # about reachability.
        allowed, why = capture_gate(args, payload)
        if not allowed:
            if why != "nothing to capture":
                eprint(why)
            return 0
    try:
        client = McpClient(args.mcp_url, args.timeout)
        client.initialize()
        if args.mode == "session-start":
            session_id = configure_session_start(client, payload, args)
            emit_session_start(session_id, args.format)
        elif args.mode == "recall":
            context = recall_context(client, payload, args)
            emit_context(context, args.format, payload.get("hook_event_name") or args.event)
        else:
            ingest_turn(client, payload, args)
            if args.format == "hermes-json":
                print("{}")
    except (urllib.error.URLError, TimeoutError, RuntimeError, OSError) as exc:
        eprint(f"{args.mode} skipped: {exc}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
