# Ferrosa Memory

[![CI](https://github.com/ferrosadb/ferrosa-memory/actions/workflows/ci.yml/badge.svg)](https://github.com/ferrosadb/ferrosa-memory/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![MCP Toplist](https://mcptoplist.com/badge/pulsemcp%2Fferrosa-memory.svg)](https://mcptoplist.com/server/pulsemcp%2Fferrosa-memory)

A coding agent forgets everything when a session ends. Ferrosa Memory is a server
that keeps what the agent learns, such as decisions, facts, open tasks and how things
are connected, and finds it again in the next session.

Claude Code, Codex and other programs use it over the
[Model Context Protocol](https://modelcontextprotocol.io) (MCP). It stores everything in a
[Ferrosa](https://github.com/ferrosadb/ferrosa) database that you run yourself. It needs no
account, no API key and no model.

## Install

You need `curl`, and macOS on Apple silicon or Linux with systemd (x86-64 or arm64). Install
the database first. This starts it as a service of your user account:

<!-- step: getting-started#database -->
```bash
curl -fsSL https://www.ferrosa.ai/install.sh | bash -s -- --service --no-password
```

Then install Ferrosa Memory:

<!-- step: getting-started#install -->
```bash
curl -fsSL https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh | bash
```

Put its programs on your path. Add this line to your shell profile as well:

<!-- step: getting-started#path -->
```bash
export PATH="$HOME/.ferrosa-memory/bin:$PATH"
fmem --version
```

## Connect your agent

Claude Code:

<!-- step: getting-started#claude-code -->
```bash
fmem harness setup --harness claude-code --yes
```

Codex:

<!-- step: getting-started#codex -->
```bash
fmem harness setup --harness codex --yes
```

Restart the agent. Then check that it can reach the memory:

<!-- step: getting-started#doctor-agents -->
```bash
fmem doctor
```

It must end with `Memory is working.` If a line says `BROKEN`, the text beside it says what
to do. Now tell the agent something to remember, start a new session, and ask for it.

For any other MCP client, see
[Connect another MCP client](docs/tutorials/getting-started/getting-started.adoc#other-client).

When all works, [change the password of the database](docs/tutorials/operate/operate.adoc#passwords).

## Guides

CI runs the commands in these guides and compares the output with what they show.

| Guide | What it covers |
| --- | --- |
| [Give your coding agent a memory](docs/tutorials/getting-started/getting-started.adoc) | The steps above in detail, and a test without an agent |
| [Use memory from a terminal and from several agents](docs/tutorials/http-and-tenants/http-and-tenants.adoc) | One HTTP server, users, separate memories for each user, HTTPS |
| [Store, find, connect and forget](docs/tutorials/using-memory/using-memory.adoc) | What an agent can do, and the list of tools |
| [Configure Ferrosa Memory](docs/tutorials/configuration/configuration.adoc) | All settings and commands, and a local model for search by meaning |
| [Look after your installation](docs/tutorials/operate/operate.adoc) | Finding faults, upgrades, backups and removal |

More about single topics:
[keeping whole folders in memory](docs/folder-monitor.md) with `fmem monitor`,
[how search results are improved](docs/recall-quality.md),
[Dream](docs/dream.md), which links names and dates across conversations with models that
you run, [servers for such models](model-servers/README.md),
[the MCP revision 2026-07-28](docs/mcp-2026-07-28.md),
[skills for agents](skills/README.md) and
[plugins for agents](plugin/README.md).

## Help

Ask a question on [Discord](https://discord.gg/BTpKMp9HRM), or
[open an issue](https://github.com/ferrosadb/ferrosa-memory/issues). Report a security
problem privately, as [SECURITY.md](SECURITY.md) describes.

To build Ferrosa Memory or to change it, see [CONTRIBUTING.md](CONTRIBUTING.md). Everybody
who takes part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

Apache License, Version 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

Copyright 2026 Ferrosa, Inc.
