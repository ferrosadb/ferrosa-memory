# GLiNER server

`ferrosa-gliner-server` finds entities and relations in a text. It runs
[GLiNER2.5 or GLiNER2](https://github.com/fastino-ai/GLiNER2) on the CPU with
ONNX Runtime. You need three things: the program, ONNX Runtime and the model.

## Set up

1. Build the program:

   ```sh
   cd model-servers
   cargo build --release -p ferrosa-gliner-server
   ```

2. Install ONNX Runtime 1.17 or newer. The program does not include it. It has
   been tested with 1.32.

   - macOS: `brew install onnxruntime`. The server finds it there.
   - Linux: unpack `onnxruntime-linux-x64-<version>.tgz` or
     `onnxruntime-linux-aarch64-<version>.tgz` from the
     [ONNX Runtime releases](https://github.com/microsoft/onnxruntime/releases)
     and pass `--onnxruntime <directory>/lib/libonnxruntime.so`.

   `--onnxruntime` or `ORT_DYLIB_PATH` names a library anywhere else. Without a
   usable library the server says how to get one and exits with status 1 before
   it opens its port.

3. Download the model, about 590 MB:

   ```sh
   uvx --from huggingface_hub hf download jugaadsrl/gliner2.5-multi-v1-onnx \
     --revision 3de2c11f55853b7919f985a59bfc8df27b5ec991 \
     --include "fp16_25/*" --exclude "*_iobinding.onnx" --local-dir gliner2.5
   ```

4. Start the server:

   ```sh
   target/release/ferrosa-gliner-server --model gliner2.5
   ```

It listens on `127.0.0.1:8791`. To use it from Memory, add this to its
configuration:

```toml
[models.extractor]
base_url = "http://127.0.0.1:8791"
model = "gliner2.5-multi-v1"
```

## Requests

```sh
curl -s http://127.0.0.1:8791/v1/ner -H 'content-type: application/json' -d '{
  "model": "gliner2.5-multi-v1",
  "text": "Zoë works for Café Müller.",
  "labels": ["person", "organization"],
  "relations": [{"name": "works for", "roles": ["head", "tail"]}]
}'
```

The reply, shortened to one entity and one role:

```json
{
  "model": "gliner2.5-multi-v1",
  "entities": [{"label": "person", "text": "Zoë", "score": 0.99, "start": 0, "end": 4}],
  "relations": [
    {"name": "works for", "slot": 0, "role": "head", "text": "Zoë", "score": 0.99, "start": 0, "end": 4}
  ],
  "latency_ms": 40
}
```

- `start` and `end` are UTF-8 byte offsets into `text`. `end` is excluded.
- Both lists are always there. An empty list means nothing was found.
- Spans that score under 0.3 are left out.
- `model` may be left out. Another model's name is a 404.
- A relation takes one to eight roles with any names.

| Limit | |
|---|---|
| Text | 32 KiB with GLiNER2.5, 8 KiB with GLiNER2 |
| Labels, relations | 64 each |
| One label, relation name or role | 256 bytes |
| All of them together | 8 KiB |

### When a relation is returned

`slot` numbers the instances of a relation. An instance is returned only when
every role is filled exactly once and no two roles have the same span. GLiNER
scores each role by itself, so with two possible heads and one tail there is no
telling which one is right, and the server does not guess.

GLiNER2.5 does not tell instances apart. A text with the same relation twice,
such as "Kim works for Acme. Sam works for Initech.", gives no `works for`
relation. Send sentences separately to get both. GLiNER2 numbers its instances
and can return both.

The words matter: labels, relation names and roles are part of what the model
reads. If a role stays empty, try a shorter name, such as `action` instead of
`action verb`.

GLiNER takes text between spaces or punctuation as one word. In languages
written without spaces, such as Chinese or Japanese, a span is a whole run of
characters.

GLiNER2.5 reads long text in windows of 384 words that overlap by 64. A
relation whose roles lie in different windows is combined from both.

## Other exports

`--model` takes a directory with the FP16 files at its top, in `fp16_25/` or in
`fp16_v2/`. The checksums of two exports are built in:

| Export | Revision |
|---|---|
| `jugaadsrl/gliner2.5-multi-v1-onnx` | `3de2c11f55853b7919f985a59bfc8df27b5ec991` |
| `jugaadsrl/gliner2-multi-v1-onnx` | `4241d7c66b648e618c89c150bf4cf418d2f83159` |

With any other export, such as your own fine-tune, write a list with
`sha256sum *` (`shasum -a 256 *` on macOS) in the directory with the files.
Pass it with `--checksums`, and name the model with `--model-name`.

## Tests with real weights

```sh
GLINER_MODEL_DIR=$PWD/gliner2.5 \
ORT_DYLIB_PATH=/opt/homebrew/lib/libonnxruntime.dylib \
cargo nextest run -p ferrosa-gliner-server --profile needs_model
```
