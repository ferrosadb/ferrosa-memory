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

Memory grows with the square of the tokens that are read at once, so a window
also ends at 1536 tokens, labels included. Prose does not get there. Long keys,
hex dumps and base64 do, and are read in shorter windows.

A run of more than 256 tokens without a space or punctuation is not taken as one
word:

- In scripts such as Chinese it is read token by token. Names in it are found
  one by one, and offsets still point into the text you sent.
- That much ASCII is data, also when it is next to another script. The model does
  not read it, and the reply has a list of such runs, which is otherwise left
  out: `"unread": [{"start": 4, "end": 4004}]`.

GLiNER2 reads the text at once and refuses more than 1536 tokens, labels
included. That is around 5 KB of English.

Time grows with the length of the text. `--threads` gives the model more than
its two CPU threads.

## Other exports

`--model` takes a directory with the FP16 files at its top, in `fp16_25/` or in
`fp16_v2/`. The checksums of two exports are built in:

| Export | Revision | Longest text | Memory |
|---|---|---|---|
| `jugaadsrl/gliner2.5-multi-v1-onnx` | `3de2c11f55853b7919f985a59bfc8df27b5ec991` | 32 KiB | up to 4 GB |
| `jugaadsrl/gliner2-multi-v1-onnx` | `4241d7c66b648e618c89c150bf4cf418d2f83159` | 1536 tokens and 8 KiB | up to 6 GB |

The memory is what the whole server used on macOS when it was sent the largest
requests it accepts, in many sizes and one after another. It was 3.6 GB and
5.3 GB. ONNX Runtime keeps most of that until the server stops.

With any other export, such as your own fine-tune, write a list with
`sha256sum *` (`shasum -a 256 *` on macOS) in the directory with the files.
Pass it with `--checksums`, and name the model with `--model-name`.

## The relation tagger

The tagger is a second, much smaller source of relations. It is off unless you
give the server its weights. It reads the grammar of a sentence: who did what,
for any verb. GLiNER instead looks for the relations it is asked for. The reply
holds what both found, and `source` says which one it was.

```sh
target/release/ferrosa-gliner-server --model gliner2.5 --model-name gliner2.5-tagger \
  --tagger tagger.json --tagger-sha256 <its SHA-256>
```

**There is no published weights file yet**, so you need one of your own in the
format below. The server checks its SHA-256 before it reads anything else, and
does not start with a file that is damaged or does not fit.

Callers may keep replies by model name, and Memory does. So give the server a
new `--model-name` whenever you add, change or remove the tagger, and put the
same name in the caller's configuration.

It answers two kinds of requested relations and ignores all others:

| Roles | Returned |
|---|---|
| `who performed the action`, `action verb`, `object affected by the action` | every verb with its subject and object |
| `head` and `tail` | subject and object, when the relation's name is the verb. `_` counts as a space |

For "I signed up for a class." the name can be `signed up for`. With base forms
in the file, `sign up for` and `signs up for` work too. "Kim was managed by
Lee." answers only to `managed by`.

- `score` is always 1. The tagger finds a relation or does not, and has no
  probability to give. It can still be wrong, so do not read 1 as certain.
- If both sources find the same relation, the reply has it twice, in two slots.
- It knows **English only**.
- It says nothing about text that the reply lists as `unread`.
- It says nothing about questions, denials, wishes, conditions, quotes and
  sentences of more than 18 words. A subject has to be a name, a noun or "I".
- A speaker in front of the text, as in "Zoë: I moved to Kraków.", is skipped.
  The subject is then "I".

The file is JSON of at most 64 MiB:

```json
{
  "pos": {"3125182148": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]},
  "arcs": {"3125182148": [0, 0, 0, 0, 0]},
  "forms": {"signed": ["sign"]}
}
```

`pos` has the weights that give each word one of 12 classes, and `arcs` the ones
for the 5 roles a word can have to a verb. Both are averaged perceptrons with
16-bit integer weights, and the keys are 32-bit FNV-1a hashes of features.
[`src/tagger/decode.rs`](src/tagger/decode.rs) defines the features, classes and
roles. `forms` lists the base forms of verbs and may be left out. Then the
second verb in "I repaired a pump and calibrated the sensors." gets no subject,
and that sentence gives nothing.
