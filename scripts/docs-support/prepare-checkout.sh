#!/usr/bin/env bash
# prepare-checkout.sh: let the tutorials install this checkout instead of a release.
#
#   scripts/docs-support/prepare-checkout.sh <target> <bin-dir> <folder>
#
# Packs the binaries in <bin-dir> as a release does, puts them in <folder> with the
# layout of the release feed, and writes <folder>/prelude for
#
#   scripts/docs/doc_blocks.py run ... --prelude <folder>/prelude
#
# With it, the installer of this checkout installs this checkout's binaries, and
# the configuration tutorial gets the stand-in for Ollama.

set -euo pipefail

die() { echo "prepare-checkout: $*" >&2; exit 1; }

[ $# -eq 3 ] || die "usage: $0 <target> <bin-dir> <folder>"
target="$1"
bin_dir="$2"
mkdir -p "$3"
folder="$(cd "$3" && pwd)"
support="$(cd "$(dirname "$0")" && pwd)"
scripts="$(dirname "$support")"
version="v0.0.0-checkout"
feed="$folder/download/$version"

"$scripts/stage-release-tarball.sh" "$target" "$bin_dir" "$version" "$feed"
(cd "$feed" && sha256sum ./*.tar.gz | sed 's#\./##' > SHA256SUMS)

cat > "$folder/prelude" <<EOF
# Written by scripts/docs-support/prepare-checkout.sh. The tutorials do not show it.
FERROSA_MEMORY_BASE_URL=file://$folder
FERROSA_MEMORY_VERSION=$version
DOCS_SUPPORT=$support
serve https://raw.githubusercontent.com/ferrosadb/ferrosa-memory/main/scripts/install.sh $scripts/install.sh
serve https://ollama.com/install.sh $support/ollama-stand-in.sh
EOF
echo "$folder/prelude"
