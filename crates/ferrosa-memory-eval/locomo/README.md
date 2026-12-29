# LoCoMo harness

Measures how well a memory server finds and answers from long conversations.
This page has no results: measure your own server.

Binary: `locomo_eval` (`crates/ferrosa-memory-eval/src/bin/locomo_eval.rs`).
Disposable server: `scripts/locomo/cleanroom.py`. Never point it at a server you
use: it writes whole conversations into it.

## License of the data

**LoCoMo is licensed [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/),
not Apache-2.0 like this repository: you must name its authors, and you may not
use it commercially.** Read the
[license](https://github.com/snap-research/locomo/blob/a9f0a462c37e3c2e5285aec393e0598e03fc9e4d/LICENSE.txt)
before you download it.

> A. Maharana, D.-H. Lee, S. Tulyakov, M. Bansal, F. Barbieri and Y. Fang.
> *Evaluating Very Long-Term Conversational Memory of LLM Agents.* ACL 2024.

Nothing of it is in this repository. The harness downloads it into the folder you
name with `--cache`. `split-seal.json` has only conversation ids, counts and
checksums. Do not commit the cache or the output of a run, both hold text of the
dataset, and do not copy its sentences or names into tests.

## Source and split

- `data/locomo10.json` from snap-research/locomo at
  `cbfbc1dba6bc53d00625212a0f22d55ffee7c1fc`, sha256
  `79fa87e9…8ff4`, checked before use (`src/locomo/dataset.rs`).
- Split sealed in `split-seal.json`: dev = conv-26, 41, 48, 49 (827
  questions); holdout = conv-30, 42, 43, 44, 47, 50 (1,159 questions).
- When you tune a server, tune on one side and keep the other for a last check. A
  score on questions you tuned with says little. The judged track below grades the
  holdout side, so tune on dev if you use it.

## Retrieval track

Recall@k per category, counted in source messages. `compare` gives the difference
between two runs with a paired-bootstrap 95% interval. `gate` compares a run with
a floors file (`ferrosa-locomo-floors/v1`) that you write from your own runs.

```sh
H=target/release/locomo_eval
python3 scripts/locomo/cleanroom.py create --root "$ROOT" --ferrosa "$FERROSA" \
  --memory target/release/ferrosa-memory-mcp --ferrosa-git-sha "$FSHA" --memory-git-sha "$MSHA"
python3 scripts/locomo/cleanroom.py start --root "$ROOT"
"$H" prepare --cache "$CACHE" --state "$ROOT/state.json" --split holdout \
  --run-label "$LABEL" --out "$OUT"
"$H" retrieval --cache "$CACHE" --state "$ROOT/state.json" --prepared "$OUT" \
  --arm baseline --out "$OUT/baseline" --harness-sha "$MSHA"
python3 scripts/locomo/cleanroom.py stop --root "$ROOT"
```

The default embedding provider is a local Ollama with `nomic-embed-text-v2-moe`.

The harness does not run Dream. The server it starts has it off.

## Judged-accuracy track: Cognee's protocol

The questions, prompts and grading are those Cognee published. Source:
topoteretes/cognee at
`1a4862999a269d9984d05acae2195b0ce9d4bf73`,
[`cognee/eval_framework/locomo/REPORT.md`](https://github.com/topoteretes/cognee/blob/1a4862999a269d9984d05acae2195b0ce9d4bf73/cognee/eval_framework/locomo/REPORT.md)
(Cognee 1.5.4). The protocol is pinned in `src/locomo/cognee.rs`:

| Part | Cognee | Pinned file (sha256 prefix) |
|---|---|---|
| Metric | LLM-judged binary accuracy, CORRECT/WRONG | |
| Scope | 1,762 of 1,986: all 96 open-domain (category 3) and 143 audit-flagged questions excluded (224, 15 overlap); adversarial included | `report_artifacts/gold_exclusions.json` (`be44dbb6`), variant `without_corrupted_golds` |
| Answer system prompt | one prompt for every question, category label hidden | `qa_prompts/unified.txt` (`5c340b1a`) |
| Answer user prompt | hybrid retriever template | `cognee/infrastructure/llm/prompts/hybrid_context_for_question.txt` (`d31a6948`) |
| Judge | separate call, system "You are a strict but fair grader. Reply with JSON only." | `prompts/locomo_judge_prompt.txt` (`3595726c`) |
| Multi-item gold | correct at half the items or more, rounding up, no contradiction | in the judge prompt |
| Adversarial | correct only when the response declines; the distractor is named unless it is itself an abstention | `metrics/llm_judge.py::render_judge_prompt` |
| Models | answer gpt-5-mini (default reasoning), judge gpt-5.1 (medium reasoning, max 6,000 completion tokens) | config, per role |
| Retrieval | hybrid, 20 passages / 20 entities / 20 facts | ours |

Files are fetched from the pinned commit and verified by sha256, not copied
in. The external audit in the exclusion list is licensed CC BY-NC 4.0 too.

The run refuses a scope other than 1,762 questions. A judge reply that
cannot be parsed is an error, not a skipped question.

### Local judged replay

Build `cargo build -p ferrosa-memory-eval --bin locomo_judged`.
The command validates the full 1,762-question Cognee scope, then intersects
it with the six holdout conversations (1,028 questions). It does not grade
dev. The input is a complete retrieval directory at k=20. Each question
gets only the retrieved source turns, with speaker and time, once each
in conversation order. The answerer sees neither category nor reference.
The judge sees only the grading prompt, in a separate request.

```sh
J=target/debug/locomo_judged
"$J" --cache "$CACHE" --run "$OUT/baseline" --out "$OUT/qa-q4" \
  --model "$Q4" --port 1234 --pilot 48
"$J" --cache "$CACHE" --run "$OUT/baseline" --out "$OUT/qa-q25" \
  --model qwen2.5-coder:7b --port 21434 --pilot 48 \
  --judge-model "$Q4" --judge-port 1234
```

Both endpoints are OpenAI-compatible loopback services. Set Q4 to the
loaded model identifier. A model that grades its own answers is not an
independent judge, so name another with `--judge-model`. Check the model
context limits before scoring.
Add `--dry-run` to validate inputs without inference. The pilot takes the
first N IDs ordered by SHA-256 of `locomo-judged-v1/<id>`, independent of
retrieval and verdicts. Omit `--pilot` for all 1,028. Use a fresh output
directory for each run. Only a completed run produces `summary.json`.
`--reader-notes` adds what the server noted on a turn, such as the date a
"yesterday" means. `--image-captions` adds the captions of the source, for a
run that `prepare --image-captions` ingested. Both change what the answerer
reads and are recorded in the summary.
To regrade external answers, pass `--answers FILE` with a JSON object
keyed by `<sample_id>:qa:<question_idx>` containing an `answer` string
per ID. Supply the original answer model name and a separate judge model
and port. The original verdict is never sent to the judge.

Retrieval workers finish one conversation before activating the next.
A source ID absent from the expected conversation fails the run. IDs can
repeat across conversations, so this guard alone cannot prove isolation.
