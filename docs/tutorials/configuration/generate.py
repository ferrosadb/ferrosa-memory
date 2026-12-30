#!/usr/bin/env python3
"""Write the tables of configuration.adoc into the folder given.

The settings and their values come from the example configuration that the
installer put on this computer. Their descriptions are in settings.txt. A setting
without a description, or a description without a setting, is an error. The
commands and their descriptions come from the help text of the installed fmem.
"""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path.home() / ".ferrosa-memory"
SECTION = re.compile(r"^(?:# )?\[([a-z_.]+)\]$")
SETTING = re.compile(r"^(# )?([a-z0-9_]+) = (.+)$")


def read_descriptions(path: Path) -> dict:
    return dict(line.split(": ", 1) for line in path.read_text(encoding="utf-8").splitlines())


def read_settings(path: Path) -> list:
    """The (section, name, value, whether it is set) of every setting in the file."""
    section, settings = "", []
    for line in path.read_text(encoding="utf-8").splitlines():
        if found := SECTION.match(line):
            section = found.group(1)
        elif found := SETTING.match(line):
            settings.append((section, found.group(2), found.group(3), found.group(1) is None))
    return settings


def settings_table(settings: list, texts: dict) -> str:
    rows, last = ['[cols="2,2,4"]', "|===", "| Setting | Value | Meaning", ""], None
    for section, name, value, is_set in settings:
        if section != last:
            rows += [f"3+h| `[{section}]`", ""]
            last = section
        shown = f"`+{value}+`" if is_set else f"_not set:_ `+{value}+`"
        rows += [f"| `{name}`", f"| {shown}", f"| {texts[f'{section}.{name}']}", ""]
    return "\n".join(rows + ["|==="]) + "\n"


def help_text(words: list) -> str:
    command = [ROOT / "bin" / "fmem", *words, "--help"]
    return subprocess.run(command, text=True, capture_output=True, check=True).stdout


def subcommands(words: list) -> list:
    """The (name, description) pairs that a command lists in its help."""
    lines = iter(help_text(words).splitlines())
    if "Commands:" not in lines:
        return []
    listed = []
    for line in lines:
        if not line.strip():
            break
        name, text = line.split(None, 1)
        if name != "help":
            listed.append((name, text))
    return listed


def command_table() -> str:
    rows = ['[cols="1,3"]', "|===", "| Command | What it does", ""]
    commands = subcommands([])
    if not commands:
        raise SystemExit("fmem --help lists no commands")
    for name, text in commands:
        below = subcommands([name])
        listed = [(f"{name} {n}", t) for n, t in below]
        # A command can also do something without one of its subcommands.
        if not below or "\nArguments:\n" in help_text([name]):
            listed.insert(0, (name, text))
        for words, meaning in listed:
            rows += [f"| `fmem {words}`", f"| {meaning}", ""]
    return "\n".join(rows + ["|==="]) + "\n"


def main(folder: Path) -> None:
    settings = read_settings(ROOT / "share" / "ferrosa-memory.example.toml")
    texts = read_descriptions(Path(__file__).with_name("settings.txt"))
    different = {f"{section}.{name}" for section, name, _, _ in settings} ^ set(texts)
    if different:
        raise SystemExit(f"settings.txt and the example configuration differ: {', '.join(sorted(different))}")
    (folder / "settings.adoc").write_text(settings_table(settings, texts), encoding="utf-8")
    (folder / "commands.adoc").write_text(command_table(), encoding="utf-8")
    print(f"{len(settings)} settings")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
