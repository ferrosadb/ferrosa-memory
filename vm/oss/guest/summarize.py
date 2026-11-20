#!/usr/bin/env python3
"""Summarize one vm/oss eval run directory as Markdown on stdout.

    summarize.py /var/lib/ferrosa-oss-eval/evals/runs/<stamp>

Reads what guest/run-evals.sh left there: sources.env, timings.tsv, the
fixture-smoke JSON logs and every *-report.json. A report that is missing or
unparseable is an error, not a blank row.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

METRICS = ("alpha_ndcg", "aspect_recall", "recall", "ndcg")


def fail(message: str) -> None:
    sys.exit(f"summarize.py: {message}")


def load_json(path: Path) -> dict:
    try:
        return json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as err:
        fail(f"{path}: {err}")
        raise


def last_json_object(path: Path) -> dict:
    """fixture-smoke --json prints one JSON document, possibly after log lines."""
    text = path.read_text()
    start = text.find("{")
    if start < 0:
        fail(f"{path} holds no JSON")
    return json.loads(text[start:])


def numeric_leaves(value, prefix: str = "", depth: int = 0) -> list[tuple[str, float]]:
    if depth > 4:
        return []
    if isinstance(value, bool):
        return []
    if isinstance(value, (int, float)):
        return [(prefix, value)]
    if isinstance(value, dict):
        out = []
        for key in sorted(value):
            out += numeric_leaves(value[key], f"{prefix}.{key}" if prefix else key, depth + 1)
        return out
    return []


def bright_row(name: str, report: dict) -> str:
    summary = report["summary"]
    cells = [f"{summary[m]['mean']:.4f}" for m in METRICS]
    # Documents searched: the cap when one applied, else the whole split.
    docs = sum(s["available_documents"] for s in report["sampling"].values())
    ingest = report.get("ingest_summary") or {}
    failed = ingest.get("entity_failed", "-") if report["backend"] == "mcp-http" else "-"
    return (f"| {name} | {report['backend']} | {report['case_count']} | {docs} | {failed} | "
            + " | ".join(cells) + " |")


def section_bright(run: Path) -> list[str]:
    lines = ["## BRIGHT-Pro (capped corpus)", "",
             "| run | backend | cases | docs searched | ingest failures | alpha-nDCG@25 | aspect recall@25 | recall@25 | nDCG@25 |",
             "|---|---|---|---|---|---|---|---|---|"]
    reports = sorted(run.glob("bright-pro-*/bright-pro-report.json"))
    if not reports:
        fail(f"no bright-pro reports under {run}")
    lines += [bright_row(p.parent.name, load_json(p)) for p in reports]
    ablations = sorted(run.glob("fusion-ablations/*/bright-pro-report.json"))
    if ablations:
        lines += ["", "## Fusion-profile ablations (BRIGHT-Pro)", "",
                  "| profile | backend | cases | docs searched | ingest failures | alpha-nDCG@25 | aspect recall@25 | recall@25 | nDCG@25 |",
                  "|---|---|---|---|---|---|---|---|---|"]
        lines += [bright_row(p.parent.name, load_json(p)) for p in ablations]
    return lines


def section_memorybench(run: Path) -> list[str]:
    path = run / "memorybench-mcp" / "memorybench-report.json"
    report = load_json(path)
    lines = ["## MemoryBench (balanced, MCP retrieval proxy; not the paper's score)", "",
             f"documents: {report['document_count']}, cases: {report['retrieval_case_count']}, "
             f"ingest: {json.dumps(report.get('ingest_summary'))[:400]}", "",
             "| metric | value |", "|---|---|"]
    lines += [f"| {k} | {v:.4f} |" if isinstance(v, float) else f"| {k} | {v} |"
              for k, v in numeric_leaves(report["retrieval_summary"])]
    return lines


def section_fixture(run: Path) -> list[str]:
    lines = ["## fixture-smoke (built-in fixtures)", "", "| backend | metric | value |", "|---|---|---|"]
    for backend in ("lexical", "mcp"):
        doc = last_json_object(run / f"fixture-smoke-{backend}.log")
        for key, value in numeric_leaves(doc):
            lines.append(f"| {backend} | {key} | {value:.4f} |" if isinstance(value, float)
                         else f"| {backend} | {key} | {value} |")
    return lines


def section_timings(run: Path) -> list[str]:
    lines = ["## Wall time", "", "| step | seconds | exit |", "|---|---|---|"]
    for row in (run / "timings.tsv").read_text().splitlines():
        name, seconds, rc = row.split("\t")
        lines.append(f"| {name} | {seconds} | {rc} |")
    return lines


def main() -> int:
    if len(sys.argv) != 2:
        fail("usage: summarize.py RUN_DIR")
    run = Path(sys.argv[1])
    sources = dict(line.split("=", 1) for line in (run / "sources.env").read_text().split())
    out = [f"# OSS eval run {run.name}", "",
           f"- ferrosa: `{sources['FERROSA_SHA']}`",
           f"- ferrosa-memory (public export of): `{sources['MEMORY_SHA']}`",
           f"- embeddings: {sources['EMBEDDINGS']} {sources.get('EMBED_MODEL', '')} "
           f"{sources.get('EMBED_MODEL_DIGEST', '')} (Ollama {sources.get('OLLAMA_VERSION', '-')})", ""]
    for section in (section_fixture, section_bright, section_memorybench, section_timings):
        out += section(run) + [""]
    print("\n".join(out))
    return 0


if __name__ == "__main__":
    sys.exit(main())
