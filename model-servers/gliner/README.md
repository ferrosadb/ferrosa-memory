# GLiNER server: details

[The main README](../README.md#gliner) shows how to set up
`ferrosa-gliner-server` and what a request looks like. It runs
[GLiNER2.5 or GLiNER2](https://github.com/fastino-ai/GLiNER2) on the CPU with an
ONNX Runtime library that you install. It has been tested with version 1.32.

`--onnxruntime` or `ORT_DYLIB_PATH` names a library that is not where Homebrew
or a Linux package puts it. Without a usable library the server says how to get
one and exits with status 1 before it opens its port.

## ONNX Runtime and telemetry

Microsoft's official builds for macOS and Linux report to Microsoft since
version 1.29, and that is on by default. The server sets
`ORT_DISABLE_TELEMETRY=1` for itself before it loads the library, whatever your
environment says. The library then creates no device id, no event and no
connection. All releases from 1.29 to 1.32 read this setting before they do
anything else, and older ones have no telemetry on these systems.

With the official 1.32.0 build for macOS the server made no connection of its
own and left no file in the home directory. A library that can report to
Microsoft but does not know the setting is refused at the start.

## When a relation is returned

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

## Text

Spans that score under 0.3 are left out.

GLiNER takes text between spaces or punctuation as one word. In languages
written without spaces, such as Chinese or Japanese, a span is a whole run of
characters.

GLiNER2.5 reads long text in windows of 384 words that overlap by 64. A
relation whose roles lie in different windows is combined from both.

Time grows with the length of the text. `--threads` gives the model more than
its two CPU threads.

## Other exports

`--model` takes a directory with the FP16 files at its top, in `fp16_25/` or in
`fp16_v2/`. The checksums of two exports are built in:

| Export | Revision | Longest text |
|---|---|---|
| `jugaadsrl/gliner2.5-multi-v1-onnx` | `3de2c11f55853b7919f985a59bfc8df27b5ec991` | 32 KiB |
| `jugaadsrl/gliner2-multi-v1-onnx` | `4241d7c66b648e618c89c150bf4cf418d2f83159` | 8 KiB |

With any other export, such as your own fine-tune, write a list with
`sha256sum *` (`shasum -a 256 *` on macOS) in the directory with the files.
Pass it with `--checksums`, and name the model with `--model-name`.
