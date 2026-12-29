# Model servers

Small HTTP servers for models that Ferrosa Memory can use. They are optional
and separate: you build them, start them and stop them yourself. Memory never
installs or starts one. It only calls the URL you configure.

| Directory | Server | Request |
|---|---|---|
| [`gliner`](gliner/README.md) | `ferrosa-gliner-server` | `POST /v1/ner`: entities and relations in a text |

This directory is its own Cargo workspace. Building Memory does not build it.

## What every server does

- It listens on `127.0.0.1`. Any other `--listen` address needs
  `--token-file FILE`, a file with mode 0600 that holds a token of 16 or more
  characters. Callers then send `Authorization: Bearer <token>`. A token given
  for a loopback address is checked too.
- It speaks plain HTTP. To reach it from another machine, put a proxy with TLS
  in front of it: Memory refuses `http://` addresses outside localhost.
- One thread runs the model, one request at a time. `--queue` more requests
  wait (32 unless you change it). When the queue is full the answer is 503 with
  `Retry-After`.
- It checks the SHA-256 of every model file before it loads the model, and
  names the file that does not match.
- It stops cleanly on Ctrl-C and SIGTERM: the running request finishes,
  waiting ones get 503.
- It sends no telemetry. The log holds no request text and no token.

`GET /healthz` needs no token. It answers 200 when the server takes requests
and 503 while the model loads:

```json
{"status":"ready","model":"...","backend":"...","revision":"..."}
```

Errors have a 4xx or 5xx status and a body that says what is wrong. Text that
is too long is refused with 413 and never shortened:

```json
{"error":{"code":"too_large","message":"text is 40000 bytes and the limit is 32768"}}
```

## Tests

```sh
cargo nextest run
```

Tests in `needs_model` modules start a server with real weights. They are not
in the default run. Each server's README names what they need:

```sh
cargo nextest run --profile needs_model
```
