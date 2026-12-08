# plugin.sh — this plugin's settings for resolve.sh. Sourced by ../bin/*.
PLUGIN_LABEL="ferrosa-memory-remote plugin"
# remote: the MCP server is reached over HTTP; only fmem (for the hooks) runs here.
PLUGIN_VARIANT=remote
PLUGIN_BIN_OVERRIDE=FERROSA_MEMORY_BIN_DIR
PLUGIN_INSTALL_HINT="Run /ferrosa-memory:setup (or ferrosa-memory-setup) to install a verified release, install Ferrosa Memory with Homebrew (brew install ferrosadb/tap/ferrosa-memory), or point FERROSA_MEMORY_BIN_DIR at a local build."
. "$PLUGIN_ROOT/libexec/resolve.sh"
