#!/usr/bin/env python3
"""A stand-in for an embedding server, for testing the tutorials only.

  embedding_stand_in.py [--port 11434]

The configuration tutorial tells the reader to install Ollama and to download a
model of about 1 GB. The test job starts this program on the same address
instead. It answers the two Ollama requests that Ferrosa Memory makes:

  GET  /api/tags    which models are installed
  POST /api/embed   the vector of each text, 768 numbers

It is not a language model. It knows the few words listed in SAME_MEANING, and
gives every other word a direction of its own. That is enough to test that the
server asks for vectors, stores them and finds an entry by one of them. The same
text always gives the same vector. It says nothing about how good a real model
is. Only the Python standard library is used.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "nomic-embed-text-v2-moe"
DIMENSIONS = 768
MAX_BODY = 1 << 20
SAME_MEANING = {
    "release": {"release", "releases", "ship", "ships", "shipping", "deploy", "deployment"},
    "day": {"day", "days", "tuesdays", "fridays", "schedule", "calendar"},
}
WORD_GROUP = {word: group for group, words in SAME_MEANING.items() for word in words}


def direction(name: str) -> list[float]:
    """A fixed pseudo-random direction for a word or a group of words."""
    raw = hashlib.shake_256(name.encode()).digest(DIMENSIONS)
    return [byte - 127.5 for byte in raw]


def embed(text: str) -> list[float]:
    """The normalised sum of the directions of the words in a text."""
    words = re.findall(r"[a-z0-9]+", text.lower()) or ["(empty)"]
    total = [0.0] * DIMENSIONS
    for name in sorted({WORD_GROUP.get(word, word) for word in words}):
        total = [a + b for a, b in zip(total, direction(name))]
    length = math.sqrt(sum(value * value for value in total))
    return [value / length for value in total]


class Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        if self.path != "/api/tags":
            self.answer(404, {"error": f"the stand-in has no {self.path}"})
            return
        self.answer(200, {"models": [{"name": f"{MODEL}:latest", "model": f"{MODEL}:latest"}]})

    def do_POST(self) -> None:
        size = int(self.headers.get("Content-Length", "0"))
        if self.path != "/api/embed" or not 0 < size <= MAX_BODY:
            self.answer(404, {"error": f"the stand-in has no {self.path} for {size} bytes"})
            return
        try:
            request = json.loads(self.rfile.read(size))
            model, texts = request["model"], request["input"]
        except (ValueError, KeyError, TypeError) as problem:
            self.answer(400, {"error": f"not an embedding request: {problem!r}"})
            return
        if model.split(":")[0] != MODEL:
            self.answer(404, {"error": f"model {model!r} not found"})
            return
        texts = [texts] if isinstance(texts, str) else texts
        self.answer(200, {"model": model, "embeddings": [embed(text) for text in texts]})

    def answer(self, status: int, body: dict) -> None:
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--port", type=int, default=11434)
    port = parser.parse_args().port
    print(f"embedding stand-in for tests, not a real model: http://127.0.0.1:{port}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()


if __name__ == "__main__":
    main()
