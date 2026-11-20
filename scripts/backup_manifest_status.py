#!/usr/bin/env python3
"""Classify one backup directory for retention: good | degraded | unverified.

Only a manifest that says `"degraded": false` is good. A manifest written
before the flag existed, an unreadable one, or a missing one proves nothing
about the dump, so it is unverified: never counted as good, never pruned as
degraded (t_35925d6d). The reason goes to stderr so the log says why.

Usage: backup_manifest_status.py <backup-dir>
"""
import json
import sys


def classify(path):
    try:
        with open(path) as f:
            flag = json.load(f).get("degraded")
    except (OSError, ValueError) as e:
        print(f"  {path}: unverified, manifest unreadable ({type(e).__name__}: {e})", file=sys.stderr)
        return "unverified"
    if flag is True:
        return "degraded"
    if flag is False:
        return "good"
    print(f"  {path}: unverified, manifest has no boolean 'degraded' flag (got {flag!r})", file=sys.stderr)
    return "unverified"


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: backup_manifest_status.py <backup-dir>")
    print(classify(sys.argv[1] + "/_manifest.json"))
