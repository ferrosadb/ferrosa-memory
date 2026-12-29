# Model servers

These are separate programs. **You build them, run them and keep them running
yourself.** Ferrosa Memory does not include them, and never starts, stops or
updates them. It only calls the URL you give it. Any other server that speaks
the same HTTP format works instead.

| Program | What it does | Request | Port | Runs on |
|---|---|---|---|---|
| [`ferrosa-gliner-server`](#gliner) | finds entities and relations in a text | `POST /v1/ner` | 8791 | CPU |
| [`ferrosa-kev-server`](#kev) | answers yes/no questions about a text with a probability | `POST /v1/systemone` | 8792 | Apple Silicon, NVIDIA, CPU (slow) |
| [`ferrosa-qrranker-server`](#qrranker) | orders documents by how well they answer a query | `POST /v1/rerank` | 8793 | Apple Silicon, NVIDIA |

No weights are included and nothing is downloaded for you. All three models are
Apache-2.0. You need Rust ([rustup](https://rustup.rs) picks the right version)
and macOS or Linux. Run every command below in this directory, `model-servers`.

Memory and time below were measured on an Apple M5 Max. The NVIDIA build
compiles and passes the tests that need no weights, but it has **not been run
with real weights** yet, so there are no numbers for it.

## MLX, for Kev and QRRanker on Apple Silicon

Both use Apple's MLX library, version 0.32.2. Get it once, with Python 3.10 or
newer, the Xcode command line tools and `jq` (part of macOS 15 and newer):

```sh
python3 -m pip install --no-deps --target ~/.local/share/mlx-0.32.2 mlx-metal==0.32.2
export MLX_ROOT=~/.local/share/mlx-0.32.2/mlx
```

The programs load MLX from that directory, so keep it.

## GLiNER

Needs 2 GB of memory for the model and up to 2 GB more for the largest requests,
and ONNX Runtime 1.17 or newer. Short texts take around 0.1 s and 32 KiB of prose
takes 10 s or more. The largest requests take over a minute.

1. Install ONNX Runtime.
   - macOS: `brew install onnxruntime`
   - Linux: unpack the archive for your CPU from the
     [ONNX Runtime releases](https://github.com/microsoft/onnxruntime/releases)
     and add `--onnxruntime <directory>/lib/libonnxruntime.so` in step 3.
2. Download the model, 590 MB:

   ```sh
   uvx --from huggingface_hub hf download jugaadsrl/gliner2.5-multi-v1-onnx \
     --revision 3de2c11f55853b7919f985a59bfc8df27b5ec991 \
     --include "fp16_25/*" --exclude "*_iobinding.onnx" --local-dir gliner2.5
   ```
3. Build and run, on macOS and Linux:

   ```sh
   cargo build --release -p ferrosa-gliner-server
   target/release/ferrosa-gliner-server --model gliner2.5
   ```

```sh
curl -s http://127.0.0.1:8791/v1/ner -H 'content-type: application/json' -d '{
  "model": "gliner2.5-multi-v1",
  "text": "Zoë works for Café Müller.",
  "labels": ["person", "organization"],
  "relations": [{"name": "works for", "roles": ["head", "tail"]}]
}'
```

```json
{
  "model": "gliner2.5-multi-v1",
  "entities": [
    {"label": "person", "text": "Zoë", "score": 0.9985334873199463, "start": 0, "end": 4},
    {"label": "organization", "text": "Café Müller", "score": 0.9967396855354309, "start": 15, "end": 28}
  ],
  "relations": [
    {"name": "works for", "slot": 0, "role": "head", "text": "Zoë", "score": 0.997285008430481, "start": 0, "end": 4, "source": "gliner"},
    {"name": "works for", "slot": 0, "role": "tail", "text": "Café Müller", "score": 0.9954082369804382, "start": 15, "end": 28, "source": "gliner"}
  ],
  "latency_ms": 121
}
```

- `start` and `end` are UTF-8 byte offsets into `text`. `end` is excluded.
- Both lists are always there. An empty list means nothing was found.
- A relation takes one to eight roles with any names. It is returned only when
  every role is filled and there is no doubt which filler belongs to it.
- `slot` tells instances of one relation apart.
- `source` says what found the relation. It is `gliner`, or `tagger` if you add
  the [relation tagger](gliner/README.md#the-relation-tagger).

| Limit | |
|---|---|
| Text | 32 KiB |
| Labels, relations | 64 each |
| One label, relation name or role | 256 bytes |
| All of them together | 1024 tokens and 8 KiB |
| Text with labels, in all [windows](gliner/README.md#text) | 65,536 tokens |

A token is a short word or a piece of a longer one. Prose stays far below the
token limits, also with 64 labels. [`gliner/README.md`](gliner/README.md) says
more about relations, long texts, data in a text, other GLiNER exports and the
optional relation tagger.

## Kev

Needs 5 GB of memory for the weights, and up to 4.5 GB more for the longest
requests. A short request takes around 0.1 s, eight questions about 8000 tokens
take 4 s.

1. Get the model. The server accepts one exact 4-bit export, and we know of no
   download of it. [`kev-loader/README.md`](kev-loader/README.md) shows how to
   make it from the public weights (`mlx-community/kev-9b-bf16`). That takes an
   Apple Silicon Mac and an 18 GB download, once. To run on Linux, copy the
   result there. Below it is in `kev-q4`.
2. Build:

   ```sh
   # Apple Silicon, with MLX_ROOT set as above
   engine/native/with-mlx.sh build --release --features metal -p ferrosa-kev-server
   # Linux with an NVIDIA GPU, Ampere or newer. Needs the driver only.
   cargo build --release --features cuda -p ferrosa-kev-server
   # CPU, on either system
   cargo build --release -p ferrosa-kev-server
   ```
3. Run:

   ```sh
   target/release/ferrosa-kev-server --model kev-q4
   ```

   For the CPU add `--cpu`. The request below then takes 3 s, and one question
   about 1000 tokens takes a minute. The server never falls back to the CPU by
   itself.

```sh
curl -s http://127.0.0.1:8792/v1/systemone -H 'content-type: application/json' -d '{
  "model": "kev-9b",
  "state": "Zoë moved to Kraków in May and sold her bicycle.",
  "questions": {
    "moved": {"type": "noul", "instructions": "Did Zoë move to Kraków?"},
    "car": {"type": "noul", "instructions": "Did Zoë buy a car?"}
  }
}'
```

```json
{
  "model": "kev-9b",
  "answers": {
    "car": {"type": "noul", "noul": 0.1},
    "moved": {"type": "noul", "noul": 0.994}
  },
  "usage": {"input_tokens": 45},
  "latency_ms": 86
}
```

- `noul` is the probability of "yes", from 0 to 1. It is also the only question
  type.
- A `state` that is a string is used as it is. Other JSON is written out as
  indented text in the order you sent it. In both, `<|name|>` becomes `<¦name¦>`,
  so that text cannot pose as a control token.
- Questions of one request do not see each other.
- Scores differ slightly between devices. A score next to your threshold can
  fall on either side of it.

| Limit | |
|---|---|
| State and one question together | 8192 tokens on Apple Silicon, 1024 on NVIDIA and the CPU |
| State | 128 KiB |
| Questions | 64, with 8 KiB of `instructions` each |

## QRRanker

Needs a GPU, 6 GB of memory for the weights and up to 4 GB more for the longest
requests. A few documents take around 0.1 s, 256 short ones take 1.3 s, and
32,000 tokens take 8 s.

1. Download the model, 5.8 GB:

   ```sh
   uvx --from huggingface_hub hf download MindscapeRAG/QRRanker \
     --revision dc868313bcd24549026681ec4515dba9ff2d7075 --local-dir qrranker
   ```
2. Build:

   ```sh
   # Apple Silicon, with MLX_ROOT set as above
   engine/native/with-mlx.sh build --release --features metal -p ferrosa-qrranker-server
   # Linux with an NVIDIA GPU. Needs the driver, and cuBLAS and NVRTC of CUDA 12.
   cargo build --release --features cuda -p ferrosa-qrranker-server
   ```
3. Run:

   ```sh
   target/release/ferrosa-qrranker-server --model qrranker --titled
   ```

`--titled` is for documents that begin with a title, a speaker or a date and a
colon. The ones from Ferrosa Memory do. Leave it out when your documents are
plain text. The model was trained on `[1] Title: text`, and a document without a
title has to be written as `[1] : text`.

```sh
curl -s http://127.0.0.1:8793/v1/rerank -H 'content-type: application/json' -d '{
  "model": "qrranker",
  "query": "Where does Zoë live now?",
  "documents": [
    "[2026-03-02] Ana: The bicycle needs a new chain.",
    "[2026-05-11] Zoë: I moved to Kraków last week.",
    "[2026-05-12] Ana: Zoë sent a photo of her new kitchen."
  ]
}'
```

```json
{
  "model": "qrranker",
  "results": [
    {"index": 1, "relevance_score": 7.276938},
    {"index": 2, "relevance_score": 3.23847},
    {"index": 0, "relevance_score": 0.30937225}
  ],
  "usage": {"input_tokens": 106}
}
```

- `index` is the position in `documents`. The best document comes first.
- The model reads all documents together, so a score depends on the others.
  Compare scores only within one reply.
- `top_n` returns that many results. `return_documents` may be `false` only.

| Limit | |
|---|---|
| Query and documents together | 32,768 tokens and 512 KiB |
| Documents | 1024 |

## What every server does

- **Checksums.** It checks the SHA-256 of every model file it uses before it
  loads the model. If one does not match, it names the file and exits.
- **Limits.** Input over a limit is refused with 413 before the model runs. It
  is never shortened. A field the server does not know is a 400, and another model's name is
  a 404. `model` may be left out.
- **Queue.** One request runs at a time and 32 more wait (`--queue`). When the
  queue is full the answer is 503 with `Retry-After`. A caller that gives up
  does not stop a request that is already running.
- **Errors** have a 4xx or 5xx status and a body that says what is wrong. An
  error never looks like an empty result.

  ```json
  {"error":{"code":"too_large","message":"the query with its documents needs 40029 tokens; the limit is 32768"}}
  ```
- **Health.** `GET /healthz` answers 200 when the server takes requests and 503
  while the model loads. It needs no token.

  ```json
  {"status":"ready","model":"qrranker","backend":"metal","revision":"sha256:2a3ac26b8bc75eac-bcaf871750830078"}
  ```
- **Connections.** At most 64 more than `--queue` may be open. A further one is
  closed without an answer. The log says when that starts and when it is over.
  Each one carries one request. A caller has 10 s for the header, 10 s for the
  body and 30 s to receive the reply. This does not keep out a caller that opens
  new connections all the time.
- **Names.** Without `--token-file` a request has to be addressed to `localhost`
  or `127.0.0.1`. Any other `Host` is a 403, so that a web page cannot reach the
  server under a name of its own.
- **Stopping.** On Ctrl-C and SIGTERM the running request finishes, waiting ones
  get 503, and the server exits. That takes as long as the request does, which
  can be over a minute. systemd kills a service after 90 s and launchd after
  20 s: raise `TimeoutStopSec` or `ExitTimeOut` if replies must not be lost. A
  second signal stops the server at once.
- **Privacy.** The servers send nothing anywhere but the replies. The log holds
  no request text and no token. ONNX Runtime, which GLiNER uses, has telemetry
  of its own, and the GLiNER server
  [turns it off](gliner/README.md#onnx-runtime-and-telemetry).

`--help` lists all options. To start a server with the machine, use your
system's service manager, such as systemd or launchd.

## On another machine

The servers listen on `127.0.0.1` and speak plain HTTP. Memory refuses `http://`
for any other host than this one. There are two ways.

**An SSH tunnel**, on the machine that runs Memory. Memory then uses
`http://127.0.0.1:8793`:

```sh
ssh -N -L 8793:127.0.0.1:8793 gpu-host
```

**A reverse proxy with TLS**, on the machine that runs the model server. Give the
server a token. Without one it refuses the proxy's requests:

```sh
(umask 077 && openssl rand -hex 32 > reranker.token)
target/release/ferrosa-qrranker-server --model qrranker --titled --token-file reranker.token
```

With [Caddy](https://caddyserver.com) the whole proxy configuration is:

```
models.example.com {
    reverse_proxy 127.0.0.1:8793
}
```

Callers send `Authorization: Bearer <token>`. The token file must have mode 0600
and holds 16 or more characters.

If the proxy is on a third machine, use `--listen` with an address it can reach.
The server refuses to start on such an address without `--token-file`. The
traffic between the two is not encrypted.

## Use them from Memory

> **Not in this version yet.** The `[models]` settings arrive in a later change
> of Ferrosa Memory. Until then Memory calls none of these servers.

In Memory's configuration file:

```toml
[models.extractor]
base_url = "http://127.0.0.1:8791"
model = "gliner2.5-multi-v1"

[models.decision]
base_url = "http://127.0.0.1:8792"
model = "kev-9b"

[models.reranker]
base_url = "https://models.example.com"
model = "qrranker"
api_key_file = "/etc/ferrosa-memory/reranker.token"  # a copy, mode 0600
timeout_ms = 60000
```

Leave out the ones you do not run. Memory gives up on a request after 30 s, or
60 s for the reranker. Set `timeout_ms` higher if your machine needs longer.

The text to be judged, extracted or ranked goes to these servers. Run them where
you would run Memory.

## Tests

This directory is its own Cargo workspace. Building Memory does not build it.

```sh
cargo nextest run
```

Tests in `needs_model` modules start a server with real weights and are not in
the default run. Pick one with `-p`, or run all three with all variables set:

```sh
export GLINER_MODEL_DIR=$PWD/gliner2.5 ORT_DYLIB_PATH=/opt/homebrew/lib/libonnxruntime.dylib
export KEV_DIR=$PWD/kev-q4 QRRANKER_DIR=$PWD/qrranker
engine/native/with-mlx.sh nextest run --release --features metal --profile needs_model
```

The profile `needs_tagger` tests GLiNER together with the relation tagger. It
needs `RELATION_TAGGER`, the path of a tagger file, besides the first two.

[`NOTICE`](NOTICE) credits the models and the code this was adapted from.
