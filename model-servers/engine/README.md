# Model engine

Inference for two small models, as a Rust library:

- **Kev** answers yes/no questions about a text with a calibrated probability.
- **QRRanker** orders documents by how well they help to answer a query. It
  reads all of them in one pass.

[The servers](../README.md) `ferrosa-kev-server` and `ferrosa-qrranker-server`
use it. It downloads nothing. A failed GPU is an error: there is no silent
fallback to the CPU.

| | Apple Silicon (`metal`) | NVIDIA on Linux (`cuda`) | CPU |
|---|---|---|---|
| Kev | yes, 8192 tokens | Ampere or newer, 1024 tokens | yes, 1024 tokens, slow |
| QRRanker | yes, 32768 tokens | yes, 32768 tokens | no |

The limit covers the whole request for QRRanker, and the state with one
question for Kev. A longer request is an error. Nothing is cut.

## Models

| Model | Files | Size |
|---|---|---|
| Kev-9B, 4-bit | see [`kev-loader`](../kev-loader/README.md) | 5 GB |
| QRRanker | see below | 6 GB |

```sh
hf download MindscapeRAG/QRRanker \
    --revision dc868313bcd24549026681ec4515dba9ff2d7075 --local-dir qrranker
```

Both are Apache-2.0. The engine checks the SHA-256 of what it loads and names a
file that differs.

## Build for Apple Silicon

The code calls [MLX](https://github.com/ml-explore/mlx) 0.32.2. The shortest way
is to link the one in Apple's Python package. You need the Xcode command line
tools and `jq`, which macOS 15 has. In `model-servers`:

```sh
python3 -m pip install --no-deps --target ~/.local/share/mlx-0.32.2 mlx-metal==0.32.2
export MLX_ROOT=~/.local/share/mlx-0.32.2/mlx
engine/native/with-mlx.sh build --release --features metal
```

The script passes its arguments to cargo, so `test` and `run` work too. It
exists because the crate `mlx-sys` always compiles its own MLX: the script gives
cargo a copy of that crate, in the target directory, with
[`mlx-build.rs`](native/mlx-build.rs) as its build script. The binaries load MLX
from `MLX_ROOT`, so keep that directory.

Without the script, `cargo build --release --features metal` lets `mlx-sys`
download MLX and compile it. That needs CMake, Xcode and its Metal Toolchain.

Another MLX, such as Homebrew's, works only if its version is 0.32.2. The script
checks that.

## Build for NVIDIA

```sh
cargo build --release --features cuda
```

Building needs no CUDA toolkit. Running needs the NVIDIA driver, and for
QRRanker also cuBLAS and NVRTC of CUDA 12.

Kev's kernels are in [`q4.cu`](native/q4.cu), and `q4.ptx` is what Clang 22.1.4
makes of them. After a change run
`CLANGXX=/path/to/clang++ engine/native/compile-ptx.sh` and commit both.
QRRanker's kernels in [`qr.cu`](native/qr.cu) are compiled when the model loads.

## Kev's rounding

Kev was trained with a normalization step that rounds once, after its learned
scale. Stock MLX also rounds before it. The engine follows the training. Set
`Options::mlx_rounding`, or start the server with `--mlx-rounding`, to get the
scores of Kev's own MLX server on the same export.

Scores differ slightly between devices, so a score next to your threshold can
fall on either side of it.

`<|name|>` in a state or question is changed to `<¦name¦>`, as Kev's server does,
so that text cannot pose as a control token.

## QRRanker's prompt

The model was trained on numbered passages with titles: `[1] Title: text`. Its
own code writes a passage without a title as `[1] : text`. `Style` picks one:

- `Untitled`, the default, for plain text.
- `Titled`, for documents that already start with a title, a speaker or a date
  and a colon. The server's option is `--titled`.

A score adds up sixteen attention heads and depends on the other documents of
the request. Compare scores only within one request.

## Tests

`cargo test` needs no model. The hardware tests compare real scores with
recorded ones and run one model at a time:

```sh
export KEV_DIR=/path/to/kev-q4 QRRANKER_DIR=/path/to/qrranker
engine/native/with-mlx.sh test --release -p model-engine \
    --features metal,hardware-tests
```

On Linux use `cargo test` with `--features cuda,hardware-tests`. Kev's test also
runs the CPU path, which takes several minutes.
