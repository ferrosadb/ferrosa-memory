#!/bin/sh
# ollama-stand-in.sh: takes the place of https://ollama.com/install.sh when CI runs
# the tutorials against a checkout. It is NOT Ollama.
#
# The configuration tutorial installs Ollama and downloads a model of about 1 GB.
# In the test, this script answers that address instead. It installs a small
# "ollama" command that knows only "pull", and starts embedding_stand_in.py on
# Ollama's address. The test summary lists the address as "from the checkout".
#
# DOCS_SUPPORT names the folder of this file. prepare-checkout.sh sets it.

set -eu

target=/usr/local/bin/ollama

echo "TEST STAND-IN for Ollama. This is not Ollama and holds no model."
if command -v ollama > /dev/null; then
  echo "an ollama command is already installed: $(command -v ollama)" >&2
  exit 1
fi

command_file=$(mktemp)
trap 'rm -f "$command_file"' EXIT
cat > "$command_file" <<'EOF'
#!/bin/sh
# Test stand-in for the ollama command. See scripts/docs-support/ollama-stand-in.sh.
if [ "$#" -ne 2 ] || [ "$1" != pull ]; then
  echo "the ollama stand-in knows only: ollama pull MODEL" >&2
  exit 2
fi
curl -fsS http://127.0.0.1:11434/api/tags | grep -q "\"$2:latest\"" || {
  echo "the ollama stand-in has no model $2" >&2
  exit 1
}
echo "TEST STAND-IN: $2 is ready"
EOF
sudo install -m 755 "$command_file" "$target"

log=$(mktemp)
setsid python3 "$DOCS_SUPPORT/embedding_stand_in.py" > "$log" 2>&1 < /dev/null &
echo "stand-in server: process $!, log $log"
curl -fs --retry 20 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:11434/api/tags
