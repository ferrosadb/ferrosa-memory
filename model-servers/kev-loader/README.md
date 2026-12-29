# Kev loader

Reads one exact export of the Kev-9B decision model: 4-bit weights in MLX's
format, a decision head and a tokenizer. [`checkpoint.sha256`](checkpoint.sha256)
lists its ten files. A file with another digest is refused by name.

The loader reads each file once and hashes the bytes it hands on, so what was
checked is what the model gets. It does not run Python, unpickle `head.pt` or
use the network. A consumer implements `Stage`, and must not use a tensor
before `commit`: only then have all digests matched.

## Get the export

We know of no download of this 4-bit export. You can make it on Apple Silicon
from the public unquantized build
[mlx-community/kev-9b-bf16](https://huggingface.co/mlx-community/kev-9b-bf16)
(Apache-2.0). It takes 18 GB for the input and 5 GB for the result. In
`model-servers`:

```sh
python3 -m venv env && . env/bin/activate
pip install mlx==0.32.2 huggingface_hub
hf download mlx-community/kev-9b-bf16 \
    --revision 6d02679cd139ea30a6b4e7c05f943765c03600e0 --local-dir kev-bf16
python kev-loader/export-q4.py kev-bf16 kev-q4
(cd kev-q4 && shasum -a 256 -c ../kev-loader/checkpoint.sha256)
```

All ten lines must say `OK`. Then `kev-bf16` can go. To use the export on
Linux, copy `kev-q4` there.

Other MLX versions may give the same model with other checksums, and the loader
refuses those.

To check an export the way the loader does:

```sh
cargo run --release -p kev-loader --example verify -- kev-q4
```
