"""Make the 4-bit Kev-9B export that this directory's loader accepts.

    python export-q4.py BF16_DIR NEW_DIR

BF16_DIR is the public unquantized MLX build of Kev-9B, whose adapter is already
merged. README.md says where to get it. Each of its four files is quantized on
its own with MLX's affine quantizer: 4 bits, groups of 64. That runs on the GPU,
so it needs Apple Silicon. checkpoint.sha256 decides whether the result is right.
"""

import json
import shutil
import sys
from pathlib import Path

import mlx.core as mx

QUANTIZATION = {"bits": 4, "group_size": 64, "mode": "affine"}
# One-dimensional tensors and the convolution kernels stay as they are.
LINEAR = ("_proj", "in_proj_qkv", "in_proj_z", "in_proj_a", "in_proj_b", "embed_tokens", "lm_head")


def quantize(shard, by_name):
    """The tensors of one file, with each linear weight split in three.

    MLX writes tensors in an order that depends on how the dictionary was
    filled. The order changes a file's checksum but not the model.
    """
    source = mx.load(str(shard))
    out = {}
    for name in sorted(source) if by_name else source:
        value = source[name]
        stem = name.removesuffix(".weight")
        if stem != name and stem.endswith(LINEAR):
            weight, scales, biases = mx.quantize(value, group_size=64, bits=4)
            out |= {name: weight, f"{stem}.scales": scales, f"{stem}.biases": biases}
        else:
            out[name] = value
    mx.eval(out)
    return out


def main(source, target):
    shards = [source / f"model-{i:05d}-of-00004.safetensors" for i in range(1, 5)]
    for shard in shards:
        if not shard.is_file():
            sys.exit(f"missing {shard}")
    target.mkdir(parents=True)
    files = {}
    total = 0
    for shard in shards:
        # The checksums belong to an export that filled the first file in MLX's
        # own order and the others by name.
        tensors = quantize(shard, by_name=shard != shards[0])
        mx.save_safetensors(str(target / shard.name), tensors, metadata={"format": "mlx"})
        total += sum(value.nbytes for value in tensors.values())
        files |= {name: shard.name for name in sorted(tensors)}
        print(f"{shard.name}: {len(tensors)} tensors", flush=True)
    for name in ("head.pt", "tokenizer.json", "tokenizer_config.json"):
        shutil.copyfile(source / name, target / name)
    config = json.loads((source / "config.json").read_text())
    config |= {"quantization": QUANTIZATION, "quantization_config": QUANTIZATION}
    origin = json.loads((source / "kev_mlx.json").read_text())
    origin |= {"quantization": QUANTIZATION, "weights_bytes": total}
    index = {"weight_map": files, "metadata": {"total_size": total}}
    for name, value in (("config", config), ("kev_mlx", origin), ("model.safetensors.index", index)):
        (target / f"{name}.json").write_text(json.dumps(value))


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: export-q4.py BF16_DIR NEW_DIR")
    main(Path(sys.argv[1]), Path(sys.argv[2]))
