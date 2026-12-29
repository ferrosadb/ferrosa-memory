#!/usr/bin/env python3
"""Disposable Ferrosa + memory server for the LoCoMo harness.

    cleanroom.py create --root DIR --ferrosa BIN --memory BIN \
        --ferrosa-git-sha SHA --memory-git-sha SHA \
        [--embedding-model M] [--embedding-provider ollama|llamacpp \
         --embedding-url URL --embedding-digest SHA256]
    cleanroom.py start --root DIR [--memory-overlay FILE] [--ner-model NAME]
    cleanroom.py stop  --root DIR

Everything lives under DIR: data, configs, logs, and `state.json` (mode
0600, holds the generated password; never print it). Ports are picked fresh
and checked against those a cluster in daily use has. The keyspace always carries the
`fmem_bench_` prefix. `stop` kills only the PIDs this script started.

Python 3.11+ standard library only.
"""
import argparse
import hashlib
import json
import os
import secrets
import signal
import socket
import subprocess
import sys
import time
import urllib.request
import uuid
from pathlib import Path

# The harness refuses the same ports (src/locomo/mod.rs).
LIVE_PORTS = set(json.loads((Path(__file__).resolve().parents[2]
                             / "crates/ferrosa-memory-eval/locomo/live-ports.json")
                            .read_text(encoding="utf-8")))
PORT_NAMES = ("cql", "graph", "bolt", "sparql", "internode", "web", "flight",
              "postgres", "memory_http")
STATE_SCHEMA = "ferrosa-locomo-cleanroom/v1"
OLLAMA = "http://127.0.0.1:11434"


def fail(message):
    print(f"cleanroom: {message}", file=sys.stderr)
    sys.exit(1)


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def port_open(port):
    with socket.socket() as sock:
        sock.settimeout(0.5)
        return sock.connect_ex(("127.0.0.1", port)) == 0


def ollama_digest(url, model):
    with urllib.request.urlopen(f"{url}/api/tags", timeout=10) as response:
        models = json.load(response)["models"]
    for entry in models:
        if entry["name"] in (model, f"{model}:latest"):
            return entry["digest"]
    fail(f"embedding model {model} is not pulled in Ollama at {url}")


def embedding_identity(args):
    """Provider, URL, model and a content digest of the exact weights."""
    provider = args.embedding_provider
    model = args.embedding_model or "nomic-embed-text-v2-moe"
    url = args.embedding_url or OLLAMA
    digest = ollama_digest(url, model) if provider == "ollama" else args.embedding_digest
    if not digest:
        fail("--embedding-digest is required for llamacpp")
    return {"provider": provider, "url": url, "model": model,
            "digest": digest, "dimensions": 768}


def write_private(path, text):
    path.write_text(text, encoding="utf-8")
    os.chmod(path, 0o600)


def load(root):
    path = Path(root) / "state.json"
    if not path.exists():
        fail(f"{path} does not exist; run create first")
    return json.loads(path.read_text(encoding="utf-8")), path


def save(state, path):
    write_private(path, json.dumps(state, indent=2) + "\n")


def version(binary):
    return subprocess.check_output([binary, "--version"], text=True, timeout=20).strip()


def create(args):
    root = Path(args.root).resolve()
    if root.exists() and any(root.iterdir()):
        fail(f"{root} must be empty or absent")
    (root / "ferrosa-data").mkdir(parents=True)
    (root / "memory-work").mkdir()
    ports = {name: free_port() for name in PORT_NAMES}
    if len(set(ports.values())) != len(ports) or LIVE_PORTS & set(ports.values()):
        fail(f"bad port pick {ports}; retry")
    password = secrets.token_urlsafe(24)
    tenant = str(uuid.uuid4())
    state = {
        "schema": STATE_SCHEMA,
        "root": str(root),
        "mcp_url": f"http://127.0.0.1:{ports['memory_http']}/mcp",
        "username": "bench",
        "password": password,
        "tenant_id": tenant,
        "keyspace": "fmem_bench_locomo",
        "dream_enabled": False,
        "ports": ports,
        "memory": {"git_sha": args.memory_git_sha, "sha256": sha256(args.memory),
                   "version": version(args.memory), "path": str(Path(args.memory).resolve())},
        "ferrosa": {"git_sha": args.ferrosa_git_sha, "sha256": sha256(args.ferrosa),
                    "version": version(args.ferrosa), "path": str(Path(args.ferrosa).resolve())},
        "embedding": embedding_identity(args),
        "pids": {},
    }
    write_private(root / "http-auth.toml",
                  f'[[principal]]\nusername = "bench"\n'
                  f'password_sha256 = "{hashlib.sha256(password.encode()).hexdigest()}"\n'
                  f'tenant_id = "{tenant}"\n')
    (root / "ferrosa.toml").write_text(f"""[storage]
data_dir = "{root / 'ferrosa-data'}"
object_store = "file://{root / 'ferrosa-data' / 'object-store'}"
[cluster]
mode = "standalone"
[cql]
bind = "127.0.0.1:{ports['cql']}"
auth_enabled = true
[graph]
bind = "127.0.0.1:{ports['graph']}"
bolt_port = {ports['bolt']}
[sparql]
bind = "127.0.0.1:{ports['sparql']}"
[internode]
bind = "127.0.0.1:{ports['internode']}"
[web]
bind = "127.0.0.1:{ports['web']}"
[flight]
bind = "127.0.0.1:{ports['flight']}"
[postgres]
bind = "127.0.0.1:{ports['postgres']}"
""", encoding="utf-8")
    save(state, root / "state.json")
    print(f"cleanroom created at {root}")


def memory_toml(state, ner_model=None):
    """ner_model=None keeps the server default; "" turns NER off."""
    root, ports = Path(state["root"]), state["ports"]
    ner_line = "" if ner_model is None else f"ner_model = {json.dumps(ner_model)}\n"
    # Ingest and scoring must not race background consolidation.
    return f"""[server]
transport = "http"
bind_addr = "127.0.0.1"
http_port = {ports['memory_http']}
auth_file = "{root / 'http-auth.toml'}"
log_level = "info"
request_timeout_seconds = 300
idle_consolidation_enabled = false

[ferrosa]
contact_points = ["127.0.0.1:{ports['cql']}"]
keyspace = "{state['keyspace']}"
replication_factor = 1
consistency = "ONE"
username = "ferrosa_user"
password = "ferrosa_user"
admin_username = "ferrosa_admin"
admin_password = "ferrosa_admin"

[embeddings]
provider = "{state['embedding']['provider']}"
base_url = "{state['embedding']['url']}"
model = "{state['embedding']['model']}"
dimensions = {state['embedding']['dimensions']}
max_input_chars = 1200
{ner_line}
[graph]
bolt_uri = "bolt://127.0.0.1:{ports['bolt']}"
username = "ferrosa_admin"
password = "ferrosa_admin"
http_url = "http://127.0.0.1:{ports['graph']}"

[viz]
enabled = false

[search]
default_limit = 20

[consolidation]
enabled = false
"""


def overlay_text(path):
    """Extra memory.toml tables (e.g. a [judge] table).

    Appended verbatim, so it may only add tables the base config does not
    define; a duplicate table makes the server refuse the config, loudly.
    """
    if not path:
        return ""
    text = Path(path).read_text(encoding="utf-8")
    return "\n" + text if text.endswith("\n") else "\n" + text + "\n"


def wait_until(check, seconds, what):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.5)
    fail(f"{what} not ready after {seconds}s")


def memory_ready(port):
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz/ready", timeout=2) as r:
            return r.status == 200
    except OSError:
        return False


def spawn(state, name, argv, env):
    log = open(Path(state["root"]) / f"{name}.log", "ab")
    process = subprocess.Popen(argv, cwd=state["root"], env=env, stdin=subprocess.DEVNULL,
                               stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    state["pids"][name] = process.pid
    return process


def server_env(root, inherited):
    """Both servers' environment. Homes and logs stay under the root: a release
    build would otherwise log beside the server its user runs every day."""
    return dict(inherited, HOME=str(root),
                FERROSA_CONFIG=str(root / "ferrosa.toml"),
                FERROSA_DATA_DIR=str(root / "ferrosa-data"),
                FERROSA_SEED_ADMIN_PASSWORD="ferrosa_admin",
                FERROSA_MEMORY_CONFIG=str(root / "memory.toml"),
                FERROSA_MEMORY_DEBUG_LOG_DIR=str(root / "logs"),
                FERROSA_MEMORY_ALLOW_LOCALHOST="true",
                FERROSA_COMMITLOG_SYNC_MODE="fsync")


def start(args):
    state, path = load(args.root)
    if state["pids"]:
        fail(f"already started ({state['pids']}); stop first")
    for name, port in state["ports"].items():
        if port_open(port):
            fail(f"{name} port {port} is in use")
    root = Path(state["root"])
    config = memory_toml(state, args.ner_model) + overlay_text(args.memory_overlay)
    env = server_env(root, os.environ)
    write_private(root / "memory.toml", config)
    spawn(state, "ferrosa", [state["ferrosa"]["path"]], env)
    save(state, path)
    wait_until(lambda: port_open(state["ports"]["cql"]), 180, "ferrosa CQL")
    spawn(state, "memory", [state["memory"]["path"], "--config", str(root / "memory.toml")],
          env)
    state["started_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    save(state, path)
    wait_until(lambda: memory_ready(state["ports"]["memory_http"]), args.ready_timeout,
               "memory server")
    print("cleanroom started")


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def ours(pid, binary):
    """True only if `pid` is still running the binary this cleanroom started."""
    result = subprocess.run(["ps", "-p", str(pid), "-o", "command="],
                            capture_output=True, text=True, check=False)
    return result.returncode == 0 and binary in result.stdout


STOP_GRACE_SECONDS = 300


def stop(args):
    state, path = load(args.root)
    for name in ("memory", "ferrosa"):
        pid = state["pids"].get(name)
        if pid is None:
            continue
        if alive(pid) and not ours(pid, state[name]["path"]):
            print(f"cleanroom: pid {pid} no longer runs {name}; not signalling it",
                  file=sys.stderr)
        elif alive(pid):
            os.kill(pid, signal.SIGTERM)
            # ferrosa flushes every memtable on SIGTERM. On a busy disk that
            # takes over 30s, and a SIGKILL makes the next start replay the
            # commit log.
            deadline = time.monotonic() + STOP_GRACE_SECONDS
            while alive(pid) and time.monotonic() < deadline:
                time.sleep(0.2)
            if alive(pid):
                print(f"cleanroom: {name} pid {pid} still running {STOP_GRACE_SECONDS}s "
                      "after SIGTERM; killing", file=sys.stderr)
                os.kill(pid, signal.SIGKILL)
        else:
            print(f"cleanroom: {name} pid {pid} had already exited", file=sys.stderr)
        del state["pids"][name]
        save(state, path)
    print("cleanroom stopped")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    c = sub.add_parser("create")
    c.add_argument("--root", required=True)
    c.add_argument("--ferrosa", required=True)
    c.add_argument("--memory", required=True)
    c.add_argument("--ferrosa-git-sha", required=True)
    c.add_argument("--memory-git-sha", required=True)
    c.add_argument("--embedding-model", default="")
    c.add_argument("--embedding-provider", choices=("ollama", "llamacpp"),
                   default="ollama")
    c.add_argument("--embedding-url", default="")
    c.add_argument("--embedding-digest", default="")
    s = sub.add_parser("start")
    s.add_argument("--root", required=True)
    s.add_argument("--memory-overlay", default="")
    s.add_argument("--ner-model", default=None,
                   help="[embeddings].ner_model; an empty string turns NER off")
    # The first start creates every memory table; on a host whose disk is
    # busy each schema flush fsyncs slowly and readiness took over 240s.
    s.add_argument("--ready-timeout", type=int, default=900)
    t = sub.add_parser("stop")
    t.add_argument("--root", required=True)
    args = parser.parse_args()
    {"create": create, "start": start, "stop": stop}[args.command](args)


if __name__ == "__main__":
    main()
