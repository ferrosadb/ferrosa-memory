# plugin.sh — this plugin's settings for resolve.sh. Sourced by ../bin/*.
PLUGIN_LABEL="ferrosa-memory plugin"
# local: this plugin runs ferrosa-memory-mcp itself. ferrosa-memory-remote sets remote.
PLUGIN_VARIANT=local
PLUGIN_BIN_OVERRIDE=FERROSA_MEMORY_BIN_DIR
PLUGIN_INSTALL_HINT="Run /ferrosa-memory:setup (or ferrosa-memory-setup) to install a verified release, install Ferrosa Memory with Homebrew (brew install ferrosadb/tap/ferrosa-memory), or point FERROSA_MEMORY_BIN_DIR at a local build."
. "$PLUGIN_ROOT/libexec/resolve.sh"
