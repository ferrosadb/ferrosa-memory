---
name: setup
description: Install or check the Ferrosa Memory binaries and config this plugin needs. Use when the ferrosa-memory MCP server failed to start, a memory hook reported that fmem is missing, or on first use of the plugin.
---

# Set up Ferrosa Memory

The plugin ships launchers, not binaries. This finds or installs what they run.

1. Run `ferrosa-memory-setup --check` with the Bash tool and show the user its
   output exactly. It lists what this plugin needs and where each part resolved
   from: `fmem` always (the hooks run it); for the local plugin also
   `ferrosa-memory-mcp`, `ferrosa` and the stdio memory config.
2. If everything resolved, stop: tell the user to reconnect the MCP server
   (`/mcp`) if it had failed.
3. Otherwise ask the user before installing, then run `ferrosa-memory-setup`
   and show its output exactly. It downloads only release binaries pinned by
   sha256 in the plugin's `releases.lock` and verifies each before installing.
4. Read the exit status, do not guess:
   - `0`: everything this plugin needs is present. Ask the user to reconnect
     the MCP server.
   - `3`: the binaries are present but the local plugin has no memory config.
     Starting a local node and provisioning a tenant are not automated yet;
     the user needs an existing Ferrosa Memory install, a `config_file` option
     pointing at a stdio config, or the remote plugin with a server URL.
   - `1`: it refused. The output says why (for example, no release pinned for
     this platform). Report that reason; do not work around it by downloading
     binaries some other way.

For the remote plugin, a failed MCP server usually means the `server_url` or
`authorization` option is wrong or the server is down; `/mcp` shows the error.
For a local development build, the user can set `FERROSA_MEMORY_BIN_DIR` to the
build's output directory before starting the harness.
