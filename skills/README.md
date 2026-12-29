# Ferrosa Memory Skills

Portable agent **skills** (slash-command playbooks) for getting the most out of Ferrosa
Memory. Each skill is a directory containing a `SKILL.md` with YAML frontmatter
(`name`, `description`) and a step-by-step body. They work with Claude Code (and any
agent that loads `SKILL.md`-style skills, e.g. Pi).

## Installation

Copy them into your agent skill directory from a source checkout
(`~/.claude/skills/` for Claude Code):

```sh
git clone https://github.com/ferrosadb/ferrosa-memory.git
cp -R ferrosa-memory/skills/* ~/.claude/skills/
```

The binary installer ([`scripts/install.sh`](../scripts/install.sh)) installs the
server and the `fmem` CLI only. It does not install skills and takes no flags.

`cp -R` copies through a same-named entry that is a **symlink** into whatever the
link points at. Such a link is usually your own catalog linked into the skill
directory, so check for one before copying (`ls -l ~/.claude/skills`).

Then invoke a skill in your agent with `/<name>` (e.g. `/set-foresight`).

## One source, many mirrors

`skills/` **in this repo is the canonical copy.** The release tarball does not
carry it and no installer copies it: the copy in an agent skill directory is one
somebody made by hand from a checkout. Two rules follow:

- **Edit here first.** The installed copy is downstream of this tree, not a peer. A copy
  that is older *here* than on a machine silently downgrades that machine the next time
  somebody copies this tree over it.
- **Compare mirrors by hash, never by eye.** Other trees carry copies of these skills (your
  own catalog, symlinked into `~/.claude/skills` or `~/.codex/skills`, or another
  worktree of this repo at an older commit). Hash every file on both sides
  (`shasum -a 256`) and compare the lists; a skill directory one side lacks is drift
  too.

The plugins under [`plugin/`](../plugin/README.md) carry byte-identical copies of the three
memory skills, and a test fails when they differ, so a change here means copying it there.

## Skills

### Using the memory (work with just the Ferrosa Memory MCP)

| Skill | What it does |
|-------|--------------|
| [`memory-session-start`](memory-session-start/SKILL.md) | Restore working context (`check_intentions` + `hybrid_search`) at session start, before reading files. |
| [`set-foresight`](set-foresight/SKILL.md) | Declare a time-bounded fact / temporary constraint (`valid_from` / `valid_until`) so search surfaces it only while valid. |
| [`consolidate-wrapup`](consolidate-wrapup/SKILL.md) | Force a consolidation pass (edges, scenes, profiles) at the end of a session. |

### Managing follow-up work (need the [`forge`](https://github.com/ferrosadb/forge) companion task board)

| Skill | What it does |
|-------|--------------|
| [`forge`](forge/SKILL.md) | Work the board directly: create, comment on, link and complete tasks (MCP tools, or the `frg` CLI). |
| [`defer`](defer/SKILL.md) | Capture surfaced-but-not-done work so it isn't lost. |
| [`whats-next`](whats-next/SKILL.md) | Answer "what's next?" by ranking open deferred work for the repo. |
| [`roadmap`](roadmap/SKILL.md) | Synthesize a Now / Next / Later roadmap from deferred work + live code TODOs + unshipped branches. |

The `forge` / `defer` / `whats-next` / `roadmap` group writes to the `forge` task board;
install [`forge`](https://github.com/ferrosadb/forge) (the open-source companion CLI/MCP
tool) to use them. The memory-usage skills need only the Ferrosa Memory MCP server.

## Writing your own

A skill is just a directory with a `SKILL.md`:

```markdown
---
name: my-skill
description: One line describing when to use it (used for relevance matching).
---

# Title

Steps the agent should follow...
```

Reference supporting files with a relative path (see `defer/references/`). Keep the
`description` action-oriented — it's what the agent matches against to decide relevance.
