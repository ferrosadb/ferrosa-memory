#!/bin/sh
# Run cargo against an installed MLX instead of compiling MLX from source.
#
#     python3 -m pip install --no-deps --target ~/.local/share/mlx-0.32.2 mlx-metal==0.32.2
#     export MLX_ROOT=~/.local/share/mlx-0.32.2/mlx
#     engine/native/with-mlx.sh build --release --features metal
#
# All arguments go to cargo. Run it inside model-servers. The binaries load
# libmlx.dylib from MLX_ROOT, so keep that directory.
set -eu

fail() {
    echo "with-mlx.sh: $1" >&2
    exit 1
}

: "${MLX_ROOT:?set it to the mlx directory of the Python package mlx-metal 0.32.2}"
root=$(cd "$MLX_ROOT" && pwd -P)
header="$root/include/mlx/version.h"
[ -f "$root/lib/libmlx.dylib" ] && [ -f "$root/lib/mlx.metallib" ] && [ -f "$header" ] ||
    fail "$root has no MLX library, shaders and headers"
version=$(awk '/define MLX_VERSION_(MAJOR|MINOR|PATCH) /{printf "%s%s", dot, $3; dot="."}' "$header")
[ "$version" = 0.32.2 ] || fail "$root holds MLX $version, but mlx-sys 0.7.0 needs 0.32.2"
case "$root${RUSTFLAGS:-}" in *" "*) fail "MLX_ROOT and RUSTFLAGS must not contain spaces" ;; esac

here=$(cd "$(dirname "$0")" && pwd -P)
cd "$here/../.."
metadata=$(cargo metadata --locked --all-features --format-version 1)
source=$(printf '%s' "$metadata" |
    jq -er '.packages[] | select(.name == "mlx-sys" and .version == "0.7.0") | .manifest_path')
# A fixed place, so that cargo can reuse what it built last time.
copy=$(printf '%s' "$metadata" | jq -er .target_directory)/mlx-sys
rm -rf "$copy.new"
mkdir -p "$copy.new"
cp -R "$(dirname "$source")/." "$copy.new"
cp "$here/mlx-build.rs" "$copy.new/build.rs"
if ! diff -rq "$copy.new" "$copy" >/dev/null 2>&1; then
    rm -rf "$copy"
    mv "$copy.new" "$copy"
fi

export MLX_ROOT="$root"
export RUSTFLAGS="${RUSTFLAGS:-} -Clink-arg=-Wl,-rpath,$root/lib"
# The setting goes after the command. Before it, cargo keeps the setting for itself
# and does not tell clippy and nextest, which then compile MLX from source.
command=${1:?name a cargo command}
shift
if [ "$command" = nextest ]; then
    verb=${1:?name a nextest command}
    shift
    exec cargo nextest "$verb" --config "paths=['$copy']" "$@"
fi
exec cargo "$command" --config "paths=['$copy']" "$@"
