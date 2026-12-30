# Dream

Our tests do not run the commands on this page.

Dream works through stored sessions in the background. It extracts entities and
dates, links them, builds chunks and indexes, and writes the results next to the
sources. Search reads those results. Every derived row names its source and the
source revision it came from. [Forgetting](#forgetting) a source removes what was
derived from it.

Dream is off by default. Turn it on in the server's config file:

```toml
[dream]
enabled = true
```

**The version that brings Dream changes the database, also with Dream off, and
there is no way back without a backup.** Read [Upgrading](#upgrading) first.

With `[dream]` on, a tenant gets a Dream worker in place of the consolidation
worker. The worker leases sessions, checkpoints each phase and resumes where it
stopped, so several servers can share one database. A server that is killed in the
middle of a session keeps its lease until the lease ends (`lease_seconds`). Until
then the session waits, and the log says so once.

| Setting | Default | Effect |
|---|---|---|
| `enabled` | `false` | Run Dream |
| `poll_seconds` | `60` | How often the worker looks for sessions to work on |
| `lease_seconds` | `300` | How long a session stays with a worker that stopped |
| `nap_enabled` | `true` | Leave the slow phases until no client has asked for anything for a while |
| `idle_seconds` | `8` | That while |
| `synthesis` | `true` | Also build topic and entity profiles |
| `ontology_path` | unset | See [Ontology](#ontology) |

A conversation gets the most out of Dream when each message is stored as JSON text
with `speaker` and `content`, and `timestamp`, `session_id` and `id` if you have
them. Claims about a speaker, dates and turn order need these. Other text is read
as it stands.

## Model servers

The server loads no model weights. Each model role is an HTTP server you run or
rent. A role without a `base_url` is off, and Dream then uses rules only.

| Section | Request | Used for |
|---|---|---|
| `[embeddings]` | `POST /v1/embeddings` (or Ollama) | chunk, entity and passage vectors |
| `[models.extractor]` | `POST /v1/ner` | mentions and relationship proposals |
| `[models.decision]` | `POST /v1/systemone` | whether a new text states the same fact as a stored one, on ingest |
| `[models.reranker]` | `POST /v1/rerank` | ordering search results |
| `[models.reader]` | `POST /v1/chat/completions` | answers with `grounded_answer` |

```toml
[models.extractor]
base_url = "http://127.0.0.1:8101"
model = "my-extractor"
# Change this when the server loads other weights. Dream then rebuilds what the
# old weights produced.
revision = "2026-12"
# Bearer token, in a file with mode 0600.
# api_key_file = "/etc/ferrosa-memory/extractor.key"
# timeout_ms = 30000
```

Plain `http` is accepted for localhost only. Any other host needs `https`.
Requests ignore proxy settings and do not follow redirects.

**Stored text leaves the process.** Dream sends session text to the embedding and
extraction servers. Ingest sends the new text and the stored one it resembles to the
decision server. Search sends the query, and for reranking and reading also the
candidate text.

Dream uses the extraction server on stored text as soon as `[models.extractor]`
has a `base_url`. There is no second switch and no ontology file is needed. It
asks for entities, for relationships, and for who did what in each turn. The
labels and relations it asks for are fixed in the source.

### Request shapes

`/v1/ner` takes `text`, `labels` and, for relationships, `relations`:

```json
{"model": "m", "text": "Lee owns a bike.", "labels": ["person"],
 "relations": [{"name": "owns", "roles": ["head", "tail"]}]}
```

The reply lists spans with UTF-8 byte offsets into `text`. A server asked for
relations must return the `relations` list, even when it is empty:

```json
{"entities": [{"label": "person", "text": "Lee", "score": 0.98, "start": 0, "end": 3}],
 "relations": [{"name": "owns", "slot": 0, "role": "head",
                "text": "Lee", "score": 0.97, "start": 0, "end": 3,
                "source": "gliner"}]}
```

`source` may be left out. It decides what Dream makes of a relation:

- From a model, a relation is a hint. It helps search find a source and is never
  shown as a fact.
- With `"source": "tagger"`, the server read the relation from the grammar of the
  sentence. If it is what the speaker says of themselves, or of somebody your
  ontology names, Dream stores it as a claim with that sentence as evidence. It
  asks for these as one relation named `action` with the roles
  `who performed the action`, `action verb` and `object affected by the action`.
  Search checks the source again before it uses a claim, and a denial in another
  turn removes it: "I didn't sell my lantern" takes back "I sold my lantern".
  Denials are compared by their words, and a denial must be about the same thing:
  "I don't own a guitar case" leaves "I own a guitar". One that only sets a limit
  leaves the claim too, as in "I won't sell it until May" or "I don't only play
  jazz". The messages stay searchable.

Memory runs no tagger itself. Without one in the server, Dream has only the
claims that its own sentence rules find.

A request has at most 8 KiB of text and 64 relations. Longer text is sent in
parts that end after a sentence. When a server answers 413, Dream halves the part
and tries again. If the server refuses 512 bytes too, the session fails with a
message that says so.

`/v1/rerank` must score every document it is sent, exactly once, as
`results[].index` and `results[].relevance_score`.

## When a server fails

A failed call is never read as "nothing found".

- Extraction: the session is not marked done. It is recorded as failed and tried
  again at the first poll at least 5 seconds later, then after twice as long each
  time, up to 5 minutes. Other sessions go on. The log has one line when sessions
  begin to fail and one when none fails any more. The 200 newest run records are
  kept.
- Embeddings: text is stored for word search without its vector, and the session
  is dreamed again once the server answers. One exception: `ingest_many` with
  `embed_missing` set stores nothing while the server is down, and says so.
- Decision, on ingest: the exact-name update proceeds as it does without a
  decision server.
- Reranking: the search fails and names the server.
- Reading: the sources are still returned, and the answer is marked
  `reader_unavailable`.

## Forgetting

When you forget a message, what Dream made from it goes at once: chunks, vectors,
claims, facts that only this message supports, and every index row that cites it.
Index rows about a speaker, place, day or topic are written again from the messages
that are left. If Dream is working on the message at that moment, the run clears what
it wrote from it before it ends. If the server is stopped in between, the next run
does.

One row stands for a name in every message that mentions it, and one link for two
names that occur together:

- A name goes when no message is left that mentions it, and a link between two names
  when none is left that mentions both.
- Otherwise it stays, without the text of the forgotten message, and cites one of the
  others.
- A name also stays, without that text, if you published it or linked it to something
  yourself.

A `retract` keeps the message itself and its own links hidden, so that `restore` can
bring them back. Dream then derives the rest again.

## Links

Two sources that mention the same name get a link, each with at most eight sources
before and after it. A name in every note of a long session thus does not cost a
link for each pair of notes. With an embedding server, names that are spelled
differently but mean nearly the same are linked too, each to its eight nearest at
most. `search` with the `datalog_frontier` does not follow Dream's links, so turning
Dream on does not change it.

## Ontology

`ontology_path` names a JSON file with entity labels, relation labels and
optional dictionaries for Dream's own rules. It does not change what the
extraction server is asked for. A file that cannot be read or parsed stops the
server at startup. Model weights in that file are refused.

## Upgrading

This version moves the database from schema 81 to 114 when it starts, whether or
not Dream is on. An older server refuses the upgraded database with
`schema downgrade detected`. The [upgrade notes](releases/dream-upgrade-notes.md)
have the steps. In short:

1. Back up the database. The backup is the only way back.
2. Stop **every** older server that uses the database. One that keeps running does
   not notice the change. The entities it writes can be stored twice, and copies of
   what it forgets can stay in what Dream derived.
3. Start the new version. With migrations turned off, apply the schema by hand
   first.

## Search settings

These belong in `[search]`. They are read at startup, so `fmem tune` cannot change
them.

| Setting | Default | Effect |
|---|---|---|
| `wordnet_dir` | unset | Also search for synonyms and antonyms. The directory holds the WordNet 3.0 files `index.*` and `data.*` for noun, verb, adj and adv |
| `parallel_reads` | `false` | Read the name, text, vector and document indexes at the same time |
| `keep_snapshot` | `false` | Keep the last searched session's turns in memory for up to a minute. A changed session is read again. On a database with several nodes that is read at `ONE`, a change can go unseen until the node that answers has it, or until the minute is over |
| `scoped_text` | `false` | Ask the text index for matches in the searched session only |
| `turn_features` | all | How conversation turns are picked and explained, see below |
| `source_dates` | `true` | Give each source the date its words resolve to, such as "next Friday" |
| `rerank_replies` | `true` | When a question names a speaker, let up to three of their direct replies take the last places of the reranked page |

`turn_features` is a list. Leave out what you do not want:

| Name | Effect |
|---|---|
| `events` | Keep the turns of one event together, with the dates they give |
| `bridge` | Add turns that share a rare term with a selected turn |
| `windows` | Let vectors for six consecutive turns vote |
| `weighted_speaker` | Count a match on the speaker as one vote instead of ranking it first |
| `references` | Add the turn that a reply refers to |
| `aggregate` | For list questions, add statements from more conversations |
| `visual` | Show the caption of an image the question asks about |
| `scheduled` | Label a plan with its proposed date |
| `recurrence` | For questions about habits, add a second mention |

`bridge`, `references`, `aggregate` and `recurrence` need `events`. A name Memory
does not know, a name listed twice, or a missing WordNet file stops the server at
startup.

## Reader prompts

The reader has built-in instructions. To use your own, name two files:

```toml
[models]
reader_system_file = "/etc/ferrosa-memory/reader-system.txt"
reader_user_file = "/etc/ferrosa-memory/reader-user.txt"
```

The first replaces the instructions. The second is the question template and must
contain `{{ question }}` and `{{ context }}` once each. Both are read at startup,
are at most 16 KiB and cannot contain `<|`. Either can be set alone.

## A machine with plenty of memory

This configuration uses every part of Dream. It needs a machine with 96 GB of memory or
more, because the reader's weights alone take about 60 GB. The model servers can
also run on another machine, behind `https` or an SSH tunnel.

| Role | Model |
|---|---|
| Embeddings | `Qwen/Qwen3-Embedding-0.6B` |
| Extractor | GLiNER 2.5 multi, with relations |
| Reranker | `MindscapeRAG/QRRanker` |
| Reader | Qwen4-35B-A3B in 8 bits, with reasoning off |
| Decision | none |

Start a server for each role, then use this config file. The ports and model names
are examples. Use those of your servers.

```toml
[server]
request_timeout_seconds = 300

[consolidation]
enabled = false

[embeddings]
provider = "openai_compatible"
base_url = "http://127.0.0.1:8790"
model = "Qwen3-Embedding-0.6B"
dimensions = 768
# The model returns 1024 values and is trained to be cut short.
truncate_dimensions = true
max_input_chars = 1200

[dream]
enabled = true
poll_seconds = 1
# ontology_path = "/etc/ferrosa-memory/ontology.json"

[search]
wordnet_dir = "/usr/share/wordnet"
parallel_reads = true
keep_snapshot = true
scoped_text = true

[models]
reader_reasoning = "none"
# reader_system_file = "/etc/ferrosa-memory/reader-system.txt"
# reader_user_file = "/etc/ferrosa-memory/reader-user.txt"

[models.extractor]
base_url = "http://127.0.0.1:8791"
model = "gliner2.5-multi-v1"
revision = "1"
# Long texts can take longer than the default of 30 seconds.
timeout_ms = 120000

[models.reranker]
base_url = "http://127.0.0.1:8793"
model = "qrranker"
revision = "1"

[models.reader]
base_url = "http://127.0.0.1:8794"
model = "qwen4-35b-a3b"
revision = "1"
timeout_ms = 300000
```

Everything not listed keeps its default. In particular `turn_features`,
`source_dates`, `rerank_replies` and Dream's `nap_enabled` and `synthesis` are
already on.

- **WordNet** is a separate download from
  [Princeton](https://wordnet.princeton.edu/download). `wordnet_dir` is the
  directory with `data.noun` in it, named `dict` in the download.
- **Reasoning.** `reader_reasoning` is sent as `reasoning_effort`. If your server
  ignores it, turn reasoning off in the server. Otherwise the answer can hit the
  token limit, and is then refused.
- **Context.** One answer reads up to 48 KiB of sources. Give the reader a context
  of at least 32,768 tokens.

Ask with the `search` tool, once Dream has worked through the session:

```json
{"query": "When did Lee buy the bike?", "session_id": "<uuid>", "scope": "session",
 "grounded": true, "grounded_answer": true, "grounded_adaptive": true,
 "grounded_hops": 2, "retrieval_mode": "system2", "entity_multihop": true,
 "fusion_profile": "all", "rerank": false, "limit": 400, "candidate_limit": 400}
```

This ranks up to 400 turns, and the rerank server picks the 50 the reader gets.
`rerank` is the older `[judge]` reranker, not `[models.reranker]`.

The answer comes with the ids of the sources the reader named for it. All sources are
read again before it is returned. If one changed or is gone, you get the sources
without an answer. `quote` marks an answer that is the whole text of its source.
Any other is marked `cited_unverified`: Memory does not judge whether a source proves
the answer.

Two more reads need no model server:

- `stats` with `view: "relationships"` and `workspace_hash` lists the newest
  relationships and links to artifacts found in that workspace.
- `explore_connections` with the traversal `entity_profile`, a `session_id` and an
  `entity_id` gives the names in that source and possible matches in others.
