# resolve.sh — find a Ferrosa binary for a plugin's launchers.
#
# Sourced (POSIX sh) by the scripts in ../bin, after they set:
#   PLUGIN_ROOT          the plugin directory
#   PLUGIN_LABEL         how messages start, e.g. "ferrosa-memory plugin"
#   PLUGIN_BIN_OVERRIDE  the NAME of the override variable, e.g. FERROSA_MEMORY_BIN_DIR
#   PLUGIN_INSTALL_HINT  what to tell a person when nothing resolves
# Every message goes to stderr: an MCP launcher's stdout is the protocol channel.
#
# Every Ferrosa plugin that ships launchers carries this file unchanged.
#
# resolve_bin NAME sets RESOLVED (the path) and RESOLVED_FROM (why), first
# match wins:
#   1. $<override>/NAME           explicit override, for a local build. Set but
#                                 missing is an error: an override that silently
#                                 fell through would run some other build than
#                                 the one asked for.
#   2. <plugin data>/bin/NAME     what the plugin's setup installs
#   3. $FERROSA_HOME/bin/NAME     an existing install (default ~/.ferrosa)
#   4. Homebrew's bin
#   5. NAME on PATH, skipping this plugin's own bin/
# Nothing found: returns 1 with RESOLVE_ERROR saying how to get one.

plugin_say() { printf '%s: %s\n' "${PLUGIN_LABEL:?}" "$*" >&2; }

# A value the harness left unsubstituted (an unset userConfig option, or a
# variable this harness does not define) reads as unset.
plugin_usable() { case "${1:-}" in '' | '${'*) return 1 ;; *) return 0 ;; esac; }

plugin_runnable() { [ -f "$1" ] && [ -x "$1" ]; }

# The plugin's persistent data directory under whichever harness launched it.
plugin_data_dir() {
  for candidate in "${FERROSA_PLUGIN_DATA:-}" "${CLAUDE_PLUGIN_DATA:-}" "${PLUGIN_DATA:-}"; do
    if plugin_usable "$candidate"; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

resolve_bin() {
  name=$1
  RESOLVED=
  RESOLVED_FROM=
  RESOLVE_ERROR=
  self_bin=$(cd "${PLUGIN_ROOT:?}/bin" && pwd -P)
  override_name=${PLUGIN_BIN_OVERRIDE:?}
  eval "override=\${$override_name:-}"

  if plugin_usable "$override"; then
    if plugin_runnable "$override/$name"; then
      RESOLVED="$override/$name"
      RESOLVED_FROM="$override_name"
      return 0
    fi
    RESOLVE_ERROR="$override_name is $override, which has no executable $name. Build it there or unset $override_name."
    return 1
  fi

  if data=$(plugin_data_dir) && plugin_runnable "$data/bin/$name"; then
    RESOLVED="$data/bin/$name"
    RESOLVED_FROM="the plugin data directory"
    return 0
  fi

  for dir in "${FERROSA_HOME:-$HOME/.ferrosa}/bin" /opt/homebrew/bin /home/linuxbrew/.linuxbrew/bin; do
    if plugin_runnable "$dir/$name"; then
      RESOLVED="$dir/$name"
      RESOLVED_FROM="an existing install"
      return 0
    fi
  done

  old_ifs=$IFS
  IFS=:
  for dir in $PATH; do
    [ -n "$dir" ] && [ -d "$dir" ] || continue
    [ "$(cd "$dir" && pwd -P)" = "$self_bin" ] && continue
    if plugin_runnable "$dir/$name"; then
      IFS=$old_ifs
      RESOLVED="$dir/$name"
      RESOLVED_FROM="PATH"
      return 0
    fi
  done
  IFS=$old_ifs

  RESOLVE_ERROR="$name is not installed. ${PLUGIN_INSTALL_HINT:?}"
  return 1
}
