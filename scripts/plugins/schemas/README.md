# Agent Plugins 1.0.0 schemas

Copied unmodified from <https://agent-plugins.org/schemas/1.0.0/> on
2026-11-19, so `scripts/plugins/validate.sh` checks the portable manifests
offline and against a fixed version.

| File | sha256 |
|---|---|
| `plugin.schema.json` | `0a4aad95ce337878ad38802ebf0daa3fde76abe3f65400c86bcbb1ec0b3ab883` |
| `mcp.schema.json` | `6539175bfcdf43085855183e86da40ea94b166547a72b47ae9a0a390516d3acb` |

The site publishes no hooks or marketplace schema: hooks are outside the
1.0.0 format, and Codex reads them through `extensions["com.openai"].hooks`.
