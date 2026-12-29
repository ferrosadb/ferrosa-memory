#!/bin/sh
# Regenerate q4.ptx from q4.cu. Clang 22.1.4 gives the committed file byte for
# byte. No CUDA toolkit is needed: q4.cu declares the few intrinsics it uses.
set -eu
cd "$(dirname "$0")"
"${CLANGXX:-clang++}" -x cuda -std=c++20 --cuda-device-only \
    --cuda-gpu-arch=sm_80 -Xclang -target-feature -Xclang +ptx75 \
    -O3 -nocudainc -nocudalib -S q4.cu -o q4.ptx
