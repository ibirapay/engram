# engram configuration (`engram.yaml`)

The installer writes `~/.claude/engram.yaml` from your answers; edit it any time and
re-run nothing (scripts read it live). Full annotated template: `engram.yaml.example`.
Resolution: env `ENGRAM_CONFIG` > `~/.claude/engram.yaml` > built-in defaults.

## Backend & tier

```yaml
backend: ollama        # ollama | claude
tier: small            # cpu | small | medium | large   (ollama only)
```

**`backend: ollama`** runs local models on a GPU box. The **tier** selects a model
preset over the mixture-of-experts roles (you don't list models unless you want to):

| tier | VRAM | harvest | distill | injection / verify | embeddings |
|---|---|---|---|---|---|
| `cpu` | none | llama3.2:1b | llama3.2:3b | llama3.2:3b | nomic-embed-text |
| `small` | ~8 GB | qwen2.5-coder:7b | llama3.1:8b | llama3.1:8b | nomic-embed-text |
| `medium` | ~16–24 GB | qwen2.5-coder:7b | gpt-oss:20b | deepseek-r1:14b | nomic-embed-text |
| `large` | ≥32 GB | qwen2.5-coder:7b | qwen3-coder:30b | deepseek-r1:32b | nomic-embed-text |

> `cpu` tier is slow — if you have no GPU, prefer `backend: claude`.

**`backend: claude`** needs no GPU; pipeline LLM steps shell out to the `claude` CLI
(`claude -p`, single-turn, no tools). Set `ANTHROPIC_API_KEY` in the daemon container.

```yaml
ollama:
  host: "http://localhost:11434"   # your Ollama endpoint (e.g. a LAN GPU box)
  timeout_seconds: 1200            # raise for big models on slow hardware
claude:
  bin: "claude"
  model: ""                        # blank = CLI default; or pin e.g. "claude-sonnet-4-6"
  max_turns: 1
embed:
  fastembed_model: "nomic-ai/nomic-embed-text-v1.5"   # CPU fallback, 768-dim (matches Ollama nomic)
  dim: 768
```

**Override a single role** regardless of tier:
```yaml
experts:
  distill: { model: "qwen3-coder:30b" }
```

## Storage
- **local** (default): memories in `~/.claude/projects/<slug>/memory`. Nothing leaves the machine.
- **github**: opt-in sync. `./install.sh --storage github --repo owner/name` writes
  `~/.claude/engram.env` with `CLAUDE_MEMORY_REPO`; the engine reads it. Needs `gh` auth.

**engram.env grammar.** `engram.env` is shell-sourced by `memory_lib.sh`, but every other reader
(the daemon, harvest, Atlas, the TUI, the Rust resolver) understands only a strict allow-list, and
a file with any other line yields no pin and one warning, never a guess. Each line must be blank, a
full-line `#` comment, an assignment `[export [-- ]]NAME=VALUE [# comment]` (`NAME` =
`[A-Za-z_][A-Za-z0-9_]*`; VALUE a bare word, `'...'` or `"..."` without `$`, backticks or
backslashes), or a bare `export [-- ]NAME [NAME...] [# comment]`. Heredocs, `if`/functions/subshells,
line continuations, `&&`/`||`/`|`, `source`, `return`/`exit`, `unset` and an unterminated quote are
outside it, and so is an assignment to a variable bash owns (`UID`, `EUID`, `PPID`, `SHELLOPTS`,
`BASHOPTS`, `BASH_VERSINFO`, `POSIXLY_CORRECT`): the first six abort a `set -e` shell and the last
switches it to POSIX mode (a bare `export UID` is fine). `install.sh` refuses to run, before it
places any file, on an existing `engram.env` that does this. The pin is the value of the last
`CLAUDE_MEMORY_SLUG=` assignment (an empty value is no pin); bare exports, other names and comments
never change it. `install.sh` only ever writes comment/blank lines it preserves and one
`export CLAUDE_MEMORY_REPO=<word>` assignment, so it stays inside the grammar (`--repo` is limited to letters, digits and `. _ / : @ + -`
for that reason).

**Which store.** Two resolvers, deliberately different, and one rule for Codex.

- Shell tools (`memory_lib.sh`: `save_memory.sh`, the AGENTS.md save line, ...): the
  `CLAUDE_MEMORY_SLUG` pin in `~/.claude/engram.env` > a caller's `$CLAUDE_MEMORY_SLUG` > the
  `$HOME`-derived default. `ENGRAM_FORCE_SLUG` is the one explicit override: set, it wins over the
  pin. It exists for a caller that names its target store on purpose (with `CLAUDE_MEMORY_SLUG`
  set to the same value), and it must be a single path component (`.`, `..` and values containing
  `/` or `\` are refused, not ignored).
- The daemon and the Rust resolver (`engram_paths` `resolve()`, used by `engram-mcp` and
  `engram-recall-hook`): env `CLAUDE_MEMORY_SLUG` > the `engram.env` pin > (Rust only, with
  `--nearest-store`) the nearest claimed store > the `$HOME` default. They do not use
  `ENGRAM_FORCE_SLUG`.

On every Codex path the `engram.env` pin is authoritative; with no pin, the store is the nearest
tenant-claimed store at or above the session's working directory (never `$HOME` or a
single-component ancestor such as `/root`, `/tmp`).

- Recall (`--nearest-store`): the pin if set, else the nearest store.
- Harvest and graduation: `memory_harvest.py --source codex` routes every session to the pin if
  set, else to the nearest store (a session under no store is skipped). The pin is read from the
  `engram.env` file, not from `$CLAUDE_MEMORY_SLUG` (the pipeline sets that per store during a
  run); a pin that is not a single path component is ignored with a warning. So on a pinned
  install only the pin is ever staged to and graduated, and recall and harvest agree. Without a
  pin, the pipeline's Codex-store graduation loop graduates each staged store with
  `ENGRAM_FORCE_SLUG` and `CLAUDE_MEMORY_SLUG` both set to it.
- Manual saves: the save command in the `AGENTS.md` block sets only `CLAUDE_MEMORY_SLUG`, so
  `memory_lib.sh` lets the pin win and on a pinned install the save lands in the store recall
  reads. It deliberately does not use `ENGRAM_FORCE_SLUG`. The block tells the agent to check
  `engram.env` for a pin first, so on a pinned install a save works from any directory, even one
  with no store on disk. Without a pin the agent saves only into the nearest existing store (and,
  when tenants are configured, only a tenant-claimed one); under none it says so.

## Safety gates (ship OFF)
```yaml
auto_graduate:    { enabled: false }   # graduate staged candidates into recall unattended
skill_autoinstall:{ enabled: false }   # auto-install vetted skills (kill-switch: touch ~/.claude/skills/auto/.disabled)
light_pass:       { enabled: true }    # cheap twice-daily pass (scoring/dedup/quarantine) — never mutates destructively
```
Turn the first two on only after you've watched the dry-run output and trust it.

Expiring stale staging is housekeeping, not graduation, so it does not wait for
`auto_graduate.enabled`: whenever the pipeline runs `memory_stage_apply.py --apply`,
candidates in `.staging/` older than `auto_graduate.staging_ttl_days` (default 14, `0`
disables) move to `.staging/.expired/` (recoverable), even with auto-graduation off. Without
`--apply` the run only reports how many it would expire.

## Daemon cadences
```yaml
daemon:
  intervals: { health: 300, graph: 1800, vector: 1800, maintenance: 21600, export: 86400, reconcile: 86400, logs: 79200 }
schedule:
  times: ["03:30", "15:30"]   # systemd timer fallback fire times
logs:
  max_mb: 8   # rotate a ~/.claude/logs/*.log over this into <name>.1.gz ...
  keep: 3     # ... keeping this many gzipped generations
```

What the daemon tasks do beyond the obvious:

- **`logs`.** Plain-text logs used to grow without bound. Writers append per
  line, so renaming a log away is safe. `llm_events.jsonl` rotates itself. The code
  default interval is `79200` (22 h, like the other daily tasks), so the daily tick
  always finds it due.
- **`graph`, `export` and `reconcile`.** `graph` runs the writer of the selected add-on:
  `engram-native-graph-sync` for sqlite, `graph_sync.py --insert` in the add-on venv for
  graphiti (and `daemon.graph_sync_limit` defaults to 25 there, every pending memory for sqlite).
  `export` and `reconcile` (default 79200 s) exist only for graphiti and are a silent permanent
  skip under any other add-on. `export` is also **off by default** under graphiti: it runs only
  with `daemon.graphiti_export: true`, and writes a verbatim copy of the memories (see below). See
  "The graphiti add-on".

- **`sync`.** `addons.sync: git` only: `engram_sync.py push`, default interval `79200` s (or
  `sync.interval_seconds`; `daemon.intervals.sync` wins when both are set). Anything but `git` is a silent
  permanent skip that spawns nothing. A clean push, and a push that the secret scanner partly refused
  (exit 4, logged), stamp; a moved remote, an unreachable remote or a missing script are failures
  (not stamped, retried next tick, the unit shows failed). See "Store sync".

## Vector store — optional
A semantic index over the `.md` store for dense recall (and, on Qdrant, fast ANN dedup).
**Off by default**; with it disabled or its store unreachable, engram falls back to pure
markdown. `vector_store.enabled` decides whether there is a vector leg at all, and
`addons.vector` decides which store serves it: **Qdrant** (the default, a server) or the
**embedded SQLite store** (a file, no service; see "Vector add-ons" below). Enable with
`./install.sh --vector` (which also flips `enabled: true`; with Qdrant it registers the
`engram-vector` MCP server and builds its venv). Embeddings reuse `engram_llm.embed()`
(768-dim), so the vector space matches the graph.

```yaml
vector_store:
  enabled: false                 # master switch (parallels the optional --graph)
  provider: qdrant
  url: "http://127.0.0.1:6333"   # loopback Qdrant
  api_key: ""                    # for Qdrant Cloud; blank for local
  collection: "engram_memory"
  on_disk: false                 # true = vectors on disk (less RAM, slower)
  timeout_seconds: 30
  recall:        { default_k: 6, threshold: 0.0 }
  duplicate_finder: { use_vector_store: true }   # light pass uses Qdrant ANN instead of O(n^2) cosine
```
Env overrides: `ENGRAM_QDRANT_URL`, `ENGRAM_QDRANT_API_KEY`, `ENGRAM_VECTOR_COLLECTION`.
The vector venv lives at `~/.claude/vector/venv`. Start the service with
`cd ~/.claude/vector && docker compose up -d`; seed/rebuild with
`vector_sync.py --rebuild`. See [vector/README.md](vector/README.md).

The vector recall/search MCP tools accept a `type` filter
(`user|feedback|project|reference`) and, by default, scope results to the current
store's `slug` (toggle below).

`url`, `api_key`, `on_disk` and `timeout_seconds` (and the three environment overrides) are
Qdrant's; `enabled`, `collection` / `wiki_collection` (they name the SQLite files too) and
`recall.threshold` apply to both stores.

### Vector add-ons

```yaml
addons:
  vector: qdrant                 # qdrant (the default) | sqlite
```

| | `qdrant` | `sqlite` |
|---|---|---|
| What it is | a Qdrant server over HTTP (`vector_store.url`) | one SQLite file per tenant and corpus under `<engram home>/index/` |
| Runs | `docker compose up -d` in `~/.claude/vector` (or a Qdrant you already have) | nothing: no service, no venv, no container |
| Search | Qdrant's cosine index | brute-force cosine over f32 BLOBs, in the process |
| Right for | a shared index, or many tens of thousands of points | what engram stores are: hundreds of memories per store, a wiki vault of a few thousand chunks |
| Written by | the Rust indexers, or the Python `vector_sync.py` | the Rust indexers only (`engram-index`, `engram-wiki-index`; the daemon and the save hook run them) |
| Needs | any embedding provider | an OpenAI-compatible embedding endpoint (`embed.url`), as the wiki always did |

Absent, null or blank means `qdrant`: **an install that never writes the key changes nothing**.
Names match exactly after trimming (no case folding), and there is no environment override. An
unknown name loads, selects nothing, turns the vector leg off with a hint
(`unknown vector add-on 'pgvector' (known: qdrant, sqlite); set addons.vector: sqlite or
addons.vector: qdrant. The vector leg is off until then`) and is reported by `addons list`
(`config.vector`); a non-string does not load, like `addons.graph`. `addons list` marks the
selected vector row only while `vector_store.enabled` is on (with the leg off, nothing serves it,
so both rows read `no`), and `config.vector` carries `addon`, `raw`, `source` (`addons` or
`default`) and `enabled`.

**Where the SQLite store lives.** `<engram home>/index/vector-<collection>.db`, where the
collection is what Qdrant would call it: `engram_memory__<tenant>` / `engram_wiki__<tenant>` on a
tenanted install, `engram_memory` / `engram_wiki` on an untenanted one, percent-encoded byte by
byte (everything but `A-Z a-z 0-9 _ . ~ -` becomes `%XX`, so two collections never share a file).
One file per tenant and corpus, not one for the install, because the collection name *is* the
tenant boundary: reaching another identity's vectors means naming its file, never forgetting a
filter, and each tenant keeps its own embedding dimension. The two corpora have different shapes
and must not share a store, and forgetting a tenant's index is one `rm`. Nothing creates the file
by reading it: a recall on a never-indexed install finds nothing and touches nothing; the first
write makes the directory, the file, WAL mode and the schema.

**What is in the file.** A `schema_version` table (a file written by a *newer* engram is refused,
and never touched), a `meta` table (`corpus`, and `dim`, the vector dimension), and one table:
`memory_points` (one row per `(slug, file)`, the same uuid5 id as Qdrant) or `wiki_chunks` (one row
per chunk, keyed by `wiki_point_id`). Vectors are stored L2-normalised as little-endian f32 BLOBs,
so a cosine is a dot product, with the row's `dim`, its embedding `space`, its freshness `sha` and
the payload a hit is shown by. A `CHECK` makes a BLOB that is not whole f32s of its row's
dimension impossible.

**The guards are Qdrant's.** *Dimension*: `ensure` of another dimension is refused ("Rebuild the
index before changing embedding spaces") unless `--rebuild`, and a vector or a query of the wrong
length is refused. *Embedding space*: every row remembers the `embedding_space_id` that produced
it, and every search filters on the active one, so after a same-dimension model change the two
spaces are never ranked together (a search returns fewer hits until the reindex reaches the rest);
the space is part of the freshness `sha`, so the next index pass replaces the old rows. *Scope*:
slug and tenant behave as on Qdrant (`recall.scope_to_slug: false` widens a search across the
tenant's own stores and no further), `recall.threshold` is a cosine floor that keeps scores *at or
above* it, and the recall's 64-hit score window is the caller's, unchanged. A wiki document whose
chunks carry more than one freshness key (an index pass cut off half way) is never reported fresh.

**Speed.** The cost is linear in the points in scope, and mostly SQLite handing the BLOBs
over, not the arithmetic. Measured on the build box (release build, warm page cache, a top-64
search with the slug scope on): **1 000 vectors of 1 024 dimensions in 4.6 ms** (median of 15;
min 4.5, max 4.7). `cargo test -p engram-vector --release --test conformance -- thousand
--nocapture` prints the number on your machine and asserts under 20 ms (a debug build asserts a
loose 1.5 s bound, since it is unoptimised). Past a few tens of thousands of points use Qdrant.

**Python.** The Python vector tooling (`vector/vector_store.py`, `vector_sync.py`, the
`engram-vector` MCP server, the near-duplicate finder behind `memory_auto_curate.py`, and the
dashboard's `/api/vector/*` endpoints) is **Qdrant-only**. It has no reader for the SQLite file:
searching it from Python would re-embed the query through an embedder that can differ from the
Rust one and would duplicate the file layout. Under `addons.vector: sqlite` each of them reports
"Qdrant-only" and skips instead of failing or probing a Qdrant nobody selected (`vector_sync.py
--status` says so; `/api/vector/stats` answers `reachable: null`, `addon: sqlite`; the Atlas
system page shows "Vector · sqlite, Embedded", not a red Qdrant card; the daemon's health line
carries `vector: sqlite` instead of `qdrant: false`; the weekly `curate` task logs why it skips,
because its near-duplicate finder is Qdrant's ANN search; `memory_light_curate.py` falls back to
its cosine finder as it does when Qdrant is down). Recall, the prompt hook, `engram-mcp`
(`memory_recall`, `wiki_search`) and both indexers work on either store. Since `vector_sync.py` is
Qdrant-only, the daemon's `vector` task under `sqlite` runs `engram-index` and nothing else (no
Python fallback: with no `engram-index` installed, or an embedding provider the Rust indexer
cannot serve, it says so and does not run), and its `wiki` task does not probe Qdrant.

**Installing.** `./install.sh --vector --vector-addon sqlite` on a fresh install writes
`addons.vector: sqlite` and `vector_store.enabled: true`, builds **no** vector venv, registers no
`engram-vector` MCP server, starts no Qdrant, and seeds the store with `engram-index --rebuild`
(best-effort: it needs the embedding endpoint). `--vector-addon` (or `ENGRAM_VECTOR_ADDON`) is for
fresh installs, like `--graph-addon`: an existing `engram.yaml` is never edited, a flag that
disagrees with it exits 2 with nothing changed, and an existing config that says `sqlite` is
honoured as written. `--no-vector` means the same for both stores: no vector step.

#### Switching vector add-ons

Switching copies nothing: **it is a re-index**. The store is rebuildable from the markdown and the
embedder, which is also why there is no copier.

```bash
# 1. set addons.vector: sqlite (or qdrant) in engram.yaml, vector_store.enabled: true
# 2. fill the new store, per memory store (and per tenant on a tenanted install):
engram-index --config ~/.claude/engram.yaml --slug <store> --rebuild     # [--tenant <name>]
engram-wiki-index --config ~/.claude/engram.yaml --tenant <name> --rebuild    # per wiki tenant
# or just wait: the daemon's vector and wiki tasks refill it incrementally.
```

Until it is filled, recall answers from its other legs (the vector leg reports `ok` with no
hits). The old store is **left alone**: the Qdrant collections stay in Qdrant, and the SQLite
files stay under `index/`, so switching back is switching the key (the old store is as fresh as
it was left; `engram-index` then catches up what changed). Delete the unused one yourself when
you are sure: `rm ~/.claude/index/vector-*.db`, or drop the `engram_memory__*` / `engram_wiki__*`
collections. Going from `qdrant` to `sqlite` also gives up what is Qdrant-only above, and
`provider`, `url` and `api_key` stop mattering.

## Hybrid recall (Reciprocal Rank Fusion)
`memory_recall` / `memory_recall_hybrid` (on `engram-rust`) fuse graph + vector +
keyword (BM25) into one ranking keyed by the memory filename, embedding the query
once; they degrade to vector+keyword on no-graph installs. `engram-graph` and
`engram-vector` no longer expose recall tools (they re-embedded the query, so a
recall through one plus `engram-rust` hit the embedding model twice). Each ranker
degrades independently.

## Reranking (`addons.rerank`)

RRF fuses the keyword, vector and graph legs by **rank only**, so the hook injects `k`
memories on nearly every prompt, related or not. A cross-encoder reads the prompt together
with each candidate and returns a real relevance score; the rerank add-on asks one for the
top fused candidates and reorders them, and can drop the ones scoring too low. It is **off by
default** and with it off recall is byte for byte what it was.

```yaml
addons:
  rerank: llama_cpp              # none (default) | llama_cpp
rerank:
  url: http://127.0.0.1:8082     # the rerank server (a base URL, .../v1, or the full .../v1/rerank)
  model: bge-reranker-v2-m3      # sent as `model`; llama-server ignores it, hosted servers need it. Omitted when empty
  api_key: ""                    # sent as `Authorization: Bearer`; never written back by the editor
  candidates: 12                 # how many fused results are reranked (1-50)
  timeout_ms: 800                # the rerank call's own deadline; in the hook also capped by what is left of inject.timeout_ms
  min_score: null                # drop reranked candidates scoring below this; unset = drop nothing
  doc_chars: 1800                # cap on each candidate's text, in characters (at least 200)
```

| key | default | meaning |
| --- | --- | --- |
| `addons.rerank` | `none` | `none` or `llama_cpp`. Matching trims and is case-sensitive. YAML `false` is `none`. Any other value loads, leaves reranking off and is reported (below). |
| `rerank.url` | empty | The server. Required when `addons.rerank: llama_cpp`; must be an absolute http(s) URL without credentials. `http://h:8082`, `http://h:8082/v1` and `http://h:8082/v1/rerank` all post to `/v1/rerank`; a URL ending in `/rerank` is used as written. |
| `rerank.model` | empty | The `model` field of the request. |
| `rerank.api_key` | empty | Bearer token. Redacted in every API view, like the other `api_key`s. |
| `rerank.candidates` | `12` | The fused results sent to the reranker. `0` means the default, more than 50 is 50. |
| `rerank.timeout_ms` | `800` | The call's deadline. `0` means the default. |
| `rerank.min_score` | unset | A candidate scoring strictly below it is dropped. The scale is the server's own (see below). |
| `rerank.doc_chars` | `1800` | The text of a candidate is what the vector indexer embeds (name, description and the first 1500 bytes of the body, secrets redacted), cut to this many characters. The prompt is cut to its first 1000 characters. |

The registry row (`addons list`: kind `rerank`, name `llama_cpp`, contract version 1, service
`rerank.url`) offers the capabilities `rerank` (reorder by score) and `score_threshold`
(`rerank.min_score`).

The query and the candidates' text go to `rerank.url`, both with secret-shaped strings redacted:
use a server you would send the embedding requests to. Reranking adds the call's latency
(up to `timeout_ms`) to every prompt it runs on, is advisory and never fails a recall.

### Where it sits

`fuse -> rerank the top candidates -> min_score drop -> cosine floor -> take k`

* The legs and the fusion are sized for `max(k, rerank.candidates)` when reranking is on;
  nothing changes in their size when it is off.
* The first `candidates` fused results are scored and sorted best first (ties keep their
  fused order). Results beyond them, which exist only when `k` is larger than `candidates`,
  follow unscored. `min_score` drops scored candidates below it.
* **The prompt hook** (`engram-recall-hook`) then applies `recall.inject.min_cosine` to the
  whole reranked pool and only then takes `recall.inject.k`, so a memory the floor drops is
  replaced by the next candidate instead of leaving a gap. Without a reranker the pool is
  exactly `k` results and nothing differs from before.
* **Full recall** (the MCP `memory_recall`, `engram-recall`, the API) reranks and cuts to the
  `k` asked for. The unfused Graphiti mode keeps Graphiti's own order and does not rerank
  (`legs.rerank` says so); with `recall.graphiti_fuse` the fused list is reranked.
* The graph facts the hook prints (`Graph facts (1-hop)`) are not scored by the reranker and
  are not touched by `min_score`.

### Fallbacks

Reranking never fails a recall and never makes the hook late. Every problem leaves the fused
order exactly as it would have been without a reranker and records why in `legs.rerank`:

| `legs.rerank` | cause |
| --- | --- |
| `ok` | the candidates were scored |
| `fallback: timed out after 800ms; the fused order was kept` | no answer within the deadline |
| `fallback: rerank server returned HTTP 503; ...` | any non-2xx status |
| `fallback: rerank request failed: ...; ...` | connection refused, reset, DNS (the address is not repeated) |
| `fallback: malformed rerank reply: ...; ...` | not JSON, no list, a missing/duplicate/out-of-range `index`, a missing or non-numeric score, or not every candidate scored (a partial reply is never used) |
| `skipped: Nms of the prompt budget left; ...` | the hook's budget had under 400 ms left after the legs (300 ms is reserved for what follows the call) |
| `skipped: no candidates` | the recall found nothing to score |
| `off: addons.rerank: unknown rerank add-on 'x' (known: none, llama_cpp); ...` | an unknown value, reported the way an unknown graph add-on is; reranking is off |
| `off: addons.rerank is llama_cpp but rerank.url is not set; ...` | selected with no URL |

In the hook the call's deadline is `min(rerank.timeout_ms, inject.timeout_ms - elapsed - 300ms)`:
the legs run first (at most 3/5 of the budget), the rerank gets what is left, so the hook never
outlasts `inject.timeout_ms` because of it. `engram-app addons list` shows the add-on
(`rerank/llama_cpp`, selected or not), the state, and the same problem text. Nothing is printed
there while it is left at the default.

### What a result carries

`results[].rerank_score` (the server's score; absent when the memory was not scored),
`rerank_ms` (the call's wall time) and, when `min_score` removed something,
`rerank_dropped: [{file, rerank_score}]`. These fields appear only when `addons.rerank` is on.

### The shadow log

With a reranker on, every hook run appends a line to `logs/rust-recall-inject/floor.jsonl`
even when `min_cosine` is unset (then `floor` is `null`, `mode` is `off` and every `decision`
is `null`), so a reranker can be evaluated with nothing enforced. Each item gains
`rerank_score` and `injected` (whether it is among the `k` the hook injects, before the
per-session dedup), and the line gains a `rerank` object:

```json
{"ts": 1764500000, "session": "...", "slug": "-root", "prompt": "...", "floor": null, "mode": "off",
 "elapsed_ms": 410, "legs": {"keyword": "ok", "vector": "ok", "graph": "fast facts", "rerank": "ok"},
 "facts": 2, "rerank": {"ms": 138, "k": 4, "dropped": []},
 "items": [{"file": "a.md", "sources": ["keyword", "vector"], "cosine": 0.61, "cosine_at_most": null,
            "decision": null, "rerank_score": 4.2, "injected": true}]}
```

To pick `min_score`, leave it unset, collect `rerank_score` for on-topic and off-topic prompts
from this log and choose a value between them. A server's scale is its own: llama-server
returns the model's raw logit (not a probability, and negative for an unrelated pair), Jina
and Cohere style servers return 0 to 1; do not copy a threshold from another server.

### The server contract (`rerank` contract version 1)

```
POST <url>/v1/rerank                     Authorization: Bearer <api_key>  (when set)
{"model": "...", "query": "...", "documents": ["...", ...], "top_n": N, "return_documents": false}
```

Accepted replies (any order, extra fields ignored, `relevance_score` or `score` as the number):

```
{"results": [{"index": 0, "relevance_score": 3.2}, ...]}      llama-server, Jina, Cohere
{"results": [{"index": 0, "score": 3.2}, ...]}
{"data": [{"index": 0, "relevance_score": 3.2}, ...]}
[{"index": 0, "score": 3.2}, ...]                               a bare list
```

Every candidate must be scored exactly once. The request uses `documents`, the Jina/Cohere
and llama-server field; a server that wants `texts` (Hugging Face text-embeddings-inference's
native `/rerank`) is not covered without a shim.

### Example: bge-reranker-v2-m3 with llama-server

Get a GGUF of `BAAI/bge-reranker-v2-m3` (convert it with llama.cpp's `convert_hf_to_gguf.py`
or use a community conversion), then run a second llama-server beside the embedding one:

```bash
llama-server -m bge-reranker-v2-m3-Q8_0.gguf --reranking --pooling rank \
  --host 127.0.0.1 --port 8082 -c 8192 -ub 2048 -ngl 99
curl -s http://127.0.0.1:8082/v1/rerank -H 'Content-Type: application/json' \
  -d '{"query": "gpu driver", "documents": ["nvidia cuda notes", "pasta recipe"], "top_n": 2}'
```

`--reranking` enables the endpoint and `--pooling rank` selects the classifier head. The
context and `-ub` (physical batch) must hold the prompt plus one candidate (up to roughly
1000 + 1800 characters); a pair that does not fit is refused by the server and shows up as
a `fallback: ... HTTP 500` (lower `rerank.doc_chars` or raise `-ub`). Then:

```yaml
addons:
  rerank: llama_cpp
rerank:
  url: http://127.0.0.1:8082
  model: bge-reranker-v2-m3
```

### Evaluating it offline

`tests/recall_eval/rerank_sim.py BIN_DIR` runs the real `engram-recall --fast` over a bundled
synthetic corpus (or `--store` / `--cases` of your own, always on a copy) against a fake rerank
server on loopback, and prints hit@4, MRR@4 and how many memories a prompt injects for the
fused order, the reranker and a sweep of `min_score` values. Its default scorer is a lexical
stand-in, so it checks the pipeline, not the model; `--scores FILE` replays scores recorded
from a real reranker. `tests/test_recall_rerank_sim.py` runs it in CI when a binary is built.

## The graph

```yaml
addons:
  graph: sqlite                  # sqlite (built in) | neo4j (needs the `neo4j` feature) | graphiti (needs the `graphiti` feature)
```

The graph is a SQLite file, `~/.claude/index/graph.db` (override with `ENGRAM_GRAPH_DB`),
read by the recall hook and the `engram-rust` MCP server and written by
`engram-native-graph-sync`. Native node identity includes the memory store slug and every
row carries the tenant. A config with no `addons:` block and no `graph.backend` uses it,
and a fresh install's `engram.yaml` says `addons.graph: sqlite` explicitly.

### Add-ons

An add-on is an optional piece of an engram build, named in a fixed registry inside the
binary. Today the registry has the graph add-ons `sqlite`, `neo4j` and `graphiti`, the embed
add-on `onnx` (the `engram-embed` server) and the wiki add-on `vault`. `sqlite` and `vault` are
always built in. `onnx` is built with the `embed-onnx` Cargo feature, and `neo4j` and `graphiti`
with Cargo features of the same names (off by default; `install.sh` turns each on when the config
selects it, see "The neo4j add-on" and "The graphiti add-on" below).

The `vector` kind has two rows, `qdrant` (service `vector_store.url`, compose
`vector/docker-compose.yml`) and `sqlite` (no service, no install step), and a real seam: a
trait pair in `engram-vector`, implemented by both stores, and `addons.vector` to pick one (see
"Vector add-ons" above). Both are always built (no Cargo feature) and claim no capabilities. A
vector row is `selected` when it is the one `addons.vector` names *and* `vector_store.enabled`
is on.

Two more kinds are **descriptors only**: rows that `addons list` shows so the whole build is in
one table, with no trait, no Cargo feature and no capabilities, because each has a single
implementation (or, for agents, no engram-side code to swap). They are always built, and their
`selected` column follows the key that already picks them; nothing about them is configured
under `addons:`. (A fourth kind, `observe`, is different: `log` and `prometheus` are
switched on by `addons.observe`, see "Recall health" below.)

| kind | rows | `selected` |
|---|---|---|
| `llm` | `ollama` (`ollama.host`), `llama_cpp` (`llama_cpp.url`), `claude`, `ccg` | the top-level `backend:` names it |
| `agent` | `claude_code`, `codex`, `hermes`, `opencode` | `-` (the installer wires each client it finds); see `connected` below |
| `sync` | `git` (store sync, see "Store sync") | `addons.sync` is `git` |

The `embed` kind has one more family of descriptor rows besides `onnx`: one per `embed.provider`
value, `llama_cpp` (alias `openai`; any OpenAI-compatible `/v1/embeddings` endpoint, service
`embed.url`, the provider the Rust indexer serves), `ollama` (service `ollama.host`) and
`fastembed` (in-process CPU embedding from Python, no service). Their `selected` is the
effective provider: an explicit `embed.provider` (case and surrounding blanks ignored), else
`ollama` while the generation `backend:` is `ollama` (the default), else `fastembed`, the same
rule as `engram_llm._embed_provider`, so exactly one of the three is `true` whenever the config
loads. `onnx` stays `null`: nothing in `engram.yaml` selects it. `tests/fixtures/embed_providers.json`
pins the names, the alias and the resolution for the Rust registry and `bin/engram_addons.py`
(`EMBED_PROVIDERS`, `embed_provider()`).

**Agent `connected`.** Each `agent` row carries `connected` and `wiring` next to `selected`
(both `null` on every other kind). `connected` answers "is engram wired into this client?"
from the client's own config files, read-only, with nothing run: `true` when every piece the
installer wires is present, `false` when the client is there and a piece is missing, `null` when
none of its config exists (not installed, or this process runs under another `HOME`). `wiring` says
which piece, as booleans only; no value from those files is ever read out.

| client | looked at | pieces |
|---|---|---|
| `claude_code` | `settings.json` in `$CLAUDE_CONFIG_DIR`, in the directory of `engram.yaml` and in `~/.claude`; `.claude.json` in `$CLAUDE_CONFIG_DIR` and in `$HOME` | `mcp`: `mcpServers.engram-rust`; `hook`: a `UserPromptSubmit` command running `engram-recall-hook` |
| `codex` | `$CODEX_HOME` (default `~/.codex`): `config.toml`, `hooks.json` | `mcp`: a `[mcp_servers.engram-rust]` table; `hook`: the same `UserPromptSubmit` command |
| `hermes` | `$HERMES_HOME` (default `~/.hermes`): `config.yaml` | `mcp`: `mcp_servers.engram` (or `engram-rust`); `hook`: a `hooks.pre_llm_call` command running `hermes-recall-hook` |
| `opencode` | `$XDG_CONFIG_HOME/opencode` (default `~/.config/opencode`): `opencode.json*`, `plugins/` | `mcp`: an `"engram…"` server key (the installer's own test); `plugin`: `plugins/engram-recall.ts`, or any plugin running `engram-recall-hook` |

It describes the process that asks: Atlas runs `addons list` as itself, so an Atlas started under
a different `HOME` or without `CLAUDE_CONFIG_DIR` reports `null` or `false` for a client wired
somewhere else. The Atlas Add-ons page shows it as Connected / Not connected / Not detected on
each agent card, with the pieces. It does not check that the client trusts the hook (Codex
asks for that separately; `engram_codex.py status` does) or that the binary still runs.

`sync` is the one kind in this table that IS configured under `addons:`: `addons.sync` is `none` (the
default, today's behaviour) or `git`. An unrecognised value loads with sync off and is reported, like an
unknown `addons.graph`: `addons.sync: unrecognised value 'x' (use none or git); sync is off until it is
fixed` (in `addons list`, and in the daemon log).

`engram-app addons list` prints the table (`--json` for scripts: `registry_version`, one row per add-on
with its `compiled` flag, capabilities and `selected`, and a `config` block, excerpted below). It reads
the config file and `ENGRAM_GRAPH_BACKEND`, needs no API token, binds nothing, and still
answers when the config is missing or invalid (the failure is part of the report). The
table output also says why a selected graph add-on would be refused; both outputs report a
`graph.backend` that `addons.graph` or the environment is overriding and any key under
`addons:` this build does not use.

A row's fields come in two kinds. `feature`, `services` and `install_deps` say **how to get**
an add-on whose code is in this source tree, and are listed whether or not this binary
contains it (for `graphiti`: feature `graphiti`, service `neo4j` at `graph.neo4j_uri`, a uv
venv at `graph/venv` pinned by `graph/requirements.txt`, and `graph/docker-compose.yml`).
`capabilities` say **what this binary serves**, so they are empty while `compiled` is false. A
row with no `feature` that is not compiled (`neo4j`) lists none of them. The capability
names are `scope:slug` / `scope:tenant` (isolates by store, or by Graphiti `group_id` = tenant
only), `fact_lookup`, `file_recall`, `native_write`, `writer_status`, `stats`, `neighbors`,
`evidence` (per file: whether the graph holds it, and which entities it names), and
for graphiti `fact_search`, `entity_resolution`, `multi_hop` and `temporal` (see below for
what each does and does not promise).

The `wiki` kind (row `wiki/vault`) is always built and is a mode, not a selection:
`addons.wiki` is `auto`, `true` or `false` (an unquoted `yes`/`on`/`no`/`off` reads as the
matching word), and a tenant is served when the mode is not `false` and the tenant declares a
`vault:`. Its capabilities are `scope:tenant`, `wiki_search`, `wiki_fetch` and `wiki_write`.
A value that is not a mode loads with the wiki off and is reported. `addons list` shows the
wiki row (`selected` is whether the wiki is on for at least one tenant) and a `config.wiki`
block (`null` when no config loaded): `mode` (`auto`/`true`/`false`, `null` for a value that is
not a mode), `raw` (the canonical word, else the trimmed text), `source`, `effective`,
`tenants` (every tenant, `true` where the wiki is on) and `problem`. The table output adds one
line such as `wiki: auto (default): on for homelab; off for smoke (no vault)`. What the switch
does everywhere is under "The wiki add-on switch" in the wiki chapter below.

```json
"config": { "loaded": true, "graph": { "addon": "sqlite", "raw": "sqlite",
            "source": "addons", "ignored_graph_backend": null },
            "vector": { "addon": "qdrant", "raw": "qdrant", "source": "default", "enabled": false },
            "unknown_keys": [] }
```

`source` is `env`, `addons`, `graph_backend` or `default`; `addon` is `null` for a name this
build does not know.

**Which add-on is selected.** The first of these that is non-empty after trimming:

1. `ENGRAM_GRAPH_BACKEND` (a process override, honoured by every reader and the writer);
2. `addons.graph`;
3. `graph.backend`;
4. `sqlite`.

Names match exactly: no case folding. `native` is the legacy spelling of `neo4j` and
`graphiti_compat` of `graphiti`, accepted wherever a name is (so `addons.graph: native`
selects `neo4j`). The Rust binaries, the daemon and Atlas (`bin/engram_addons.py`) all
apply this rule, and `tests/fixtures/addon_aliases.json` is the table both sides are tested
against.

**What loads.** `graph.backend` keeps its old vocabulary: exactly `sqlite`, `native` or
`graphiti_compat`, anything else makes the config fail to load. `neo4j` and `graphiti` are
valid only under `addons.graph` and in `ENGRAM_GRAPH_BACKEND`. That keeps a config written
by 2.0 loadable by an engram 1.9.x. `addons.graph` is never a load error: an unknown name
loads and is refused when the graph is opened (`unknown graph add-on '<x>' (known: sqlite,
neo4j, graphiti)`), and an unknown key under `addons:` loads and is listed by `addons list`
as a warning (a mistyped `addons.grph: graphiti` therefore selects the default, so check
`addons list` after editing). The one load error is a value that is not a string
(`addons.graph must be a string`). An empty `addons:` is the empty block. An engram 1.9.x
ignores `addons:` entirely and reads `graph.backend` (default `sqlite`), so during a mixed
rollout set both keys.

**An add-on that is not built in.** The config still loads. The graph leg of recall is off
and says why, recall keeps answering from the keyword and vector legs, `engram-native-graph-sync`
exits non-zero, and the daemon's graph job logs the hint and runs nothing. The hint depends
on what was selected and where, because the fix is different:

- `graph.backend: native` (the legacy spelling, from the file): the 1.5.0 text, `graph.backend:
  native was removed in 1.5.0. Copy the graph once with engram-graph-to-sqlite, then set
  graph.backend: sqlite`.
- `neo4j` or `native` from `addons.graph`, in a build without the `neo4j` feature: "to keep it,
  rebuild with the `neo4j` feature (install.sh builds it when neo4j is selected), or copy it once
  with `engram-graph-to-sqlite`, then set `addons.graph: sqlite`". In a build with the feature
  there is no hint: the add-on is selectable, under either spelling, and `graph.backend: native`
  opens it too (a 1.4 config gets its graph back).
- `graphiti` or `graphiti_compat`, from any source, in a build without the `graphiti`
  feature: the graphiti add-on is not built into this engram, the existing Graphiti graph is
  not read, written or changed, `addons.graph: sqlite` switches to the built-in SQLite graph
  (which starts empty), and the hint ends "to keep Graphiti, rebuild with the `graphiti` feature
  (install.sh does this when addons.graph selects it)". In a build that has the feature
  there is no hint: the add-on is selectable. These hints never recommend
  `engram-graph-to-sqlite`: it copies only native `Engram*` Neo4j graphs, so on a Graphiti graph
  it would produce an empty copy (and never for any Graphiti setup, built in or not).
- From `ENGRAM_GRAPH_BACKEND` (which beats `addons.graph`, so naming a config key would not
  help): every hint says to unset `ENGRAM_GRAPH_BACKEND` or set it to `sqlite`.

To keep an old Neo4j (`native`) graph where it is, select the neo4j add-on (see "The neo4j
add-on" below). To move it to SQLite instead, run `engram-graph-to-sqlite` (read-only on Neo4j;
it fails unless memories, facts, embedded facts and triples all match) or `engram-graph-copy
--from neo4j --to sqlite` (verified row by row, see "Copying a graph") and set
`addons.graph: sqlite` (or `graph.backend: sqlite`, the same thing). The `neo4j_*` keys are read
by that command and by the neo4j and graphiti add-ons.

The Atlas and `engram-app` config editors show the selected value as written (the
environment is not part of it: they edit the file) and can change it:

- The editor lists the graph add-ons (`graph_addons` in the Rust editor's response, `graphAddons`
  in Atlas: name, summary, `compiled`, `selected`, `feature`). The value you send may be a name or a
  legacy alias, and comes back as the canonical name when this build knows it.
- **An unchanged selection** (the same value, or two spellings of one add-on, including an unknown
  or unbuilt current value) saves, and no graph key is written, so every other field is saveable
  on any box.
- **A change** needs confirmation: validate returns `graph_switch: {from, to}` and `warnings`, and
  save must carry `confirm_graph_switch` naming the target (Atlas shows a checkbox). The server
  checks it after the revision check, so a request without it is a 400. An unknown target is
  refused. A target that is not built but names a feature (`graphiti` or `neo4j` on a default
  build) is accepted with a warning: it takes effect after `install.sh` rebuilds with
  that feature, and until then the graph leg is off.
- **What is written**, on a change only: the key the readers use. `addons.graph` gets the canonical
  name, and a non-default `graph.backend` already in the file is rewritten too, with the legacy
  spelling (`sqlite`, `native`, `graphiti_compat`), so the two keys keep resolving equal. When the
  file has no `addons.graph`, the legacy spelling goes into `graph.backend`. A save never creates
  an `addons:` block, and never creates `graph.backend` when `addons.graph` is in use.
- **Rust API down.** Atlas falls back to editing the file itself. It then accepts only an unchanged
  selection (and writes no graph key) and answers a change with 400 "changing the graph add-on
  needs the Rust API, which is unreachable". The select is disabled, with "restart engram-api to
  change the graph add-on", when the API sends no `graph_addons` (the fallback, or a Rust API that
  predates this).
- A save changes only the selection. It moves no data between add-ons (see `engram-graph-to-sqlite`
  above), and a change to a graph add-on that is not built takes effect only once `install.sh`
  has rebuilt.

`install.sh` warns about a legacy selection in an existing `engram.yaml` with the same
wording; it ignores `ENGRAM_GRAPH_BACKEND`, which belongs to the services' environment, not
the installer's. When the selected add-on is `graphiti` and the built `engram-app` has it, the
installer says so (`graph add-on graphiti: built into this engram and selected by ...`) and
does not warn.

**The installer and the Rust build.** `install.sh` builds the Rust binaries before it places
any file, and a failed build stops the install with nothing changed (`ENGRAM_RUST_BUILD=best-effort`
warns and keeps the installed binaries; `skip` never runs cargo; a missing `cargo` is only a
warning). It builds with `--no-default-features`, so `engram-embed` (the `onnx` embed add-on) is
built and installed only with `--embed-onnx` / `ENGRAM_EMBED_ONNX=yes`, or when
`~/.claude/rust/engram-embed` is already installed; `--no-embed-onnx` forces it off. Nothing in
`engram.yaml` selects it: `embed.provider: fastembed` embeds in-process in Python. The
`embed-onnx` feature needs a prebuilt onnxruntime that wants glibc 2.38 (EL9 has 2.34), so build
with `cargo build -p engram-app --bins --no-default-features` on such a box.

The built binary also picks the add-on features. After the first build the installer asks it
(`engram-app addons list --json`) which graph add-on the config selects and whether that row
is compiled; when the row names a Cargo `feature` the build lacks (`graphiti`), it builds once
more with `--features graphiti` and asks again. There is no add-on-to-feature table in the
installer. By hand: `cargo build -p engram-app --bins --no-default-features --features graphiti`.

The writer needs **both** an OpenAI-compatible embedding endpoint (`embed.url`, or
`llama_cpp.url` as a fallback) and an OpenAI-compatible generation endpoint for fact
extraction (`llama_cpp.url`). Note that this is `llama_cpp.url` specifically, *not*
`backend` — `backend` selects the Python pipeline's generation backend, so `backend: ollama`
with an OpenAI-compatible `llama_cpp.url` alongside it is a perfectly serviceable setup. With
either endpoint missing, the daemon's graph job **skips and says so** each run.

Endpoint URLs must not embed credentials — `https://user:pass@host/v1` is rejected. Those URLs
are published by `/api/v1/status` and the model editor, which would route the password
around the redaction that `api_key` gets.

`ENGRAM_GRAPH_BACKEND` temporarily overrides `addons.graph` and `graph.backend` for a process
and is honoured by the reader and the writer alike (see "Add-ons" above for the order).

The prompt hook is separate: it always runs in fast mode (local BM25 + vector + one
graph fact query) under the much shorter
`recall.inject.timeout_ms` budget, because a prompt that waits is worse than a
prompt without recall.

```yaml
recall:
  scope_to_slug: true            # restrict vector/hybrid recall to the current store's slug
  hybrid:
    enabled: true
    k_rrf: 60                    # RRF constant (standard 60)
    default_k: 6                 # fused memories returned
    weights: { graph: 1.0, vector: 1.0, keyword: 1.0 }
  inject:                        # auto-recall on every prompt (UserPromptSubmit hook)
    enabled: true
    k: 4                         # memories per injection
    max_facts: 6                 # 1-hop graph facts per injection
    timeout_ms: 2500             # wall-clock budget for the whole injection
    min_cosine: 0                # relevance floor; 0 = off (0.45 measured on bge-m3)
    floor_mode: shadow           # shadow = log only | enforce = drop under the floor
  graphiti_fuse: false           # graphiti add-on: fuse Graphiti with keyword + vector
  graphiti_file_rank: count      # graphiti add-on: order files by fact count | best edge rank
  vector:
    max_query_chars: 0           # cap on the query text sent to the embedder; 0 = no cap
```

**File order in Graphiti mode.** `recall.graphiti_file_rank` decides how the add-on orders the
files of a recall. `count` (the default, and the order before 2.1) ranks a file by how many of
the returned facts name it, so a file named by three weak facts outranks a file named by the one
fact Graphiti ranked first. `best` ranks a file by its best (lowest) edge rank, the position of
its best fact in Graphiti's own result list, and breaks a tie by fact count. The facts listed
under each file, the `k` cut and the fused mode (`graphiti_fuse`, where this order is one RRF
voter) work the same either way. The ordering runs in `graph/memory_graph_recall.py`, which reads
the key from the `engram.yaml` the recall passes it (`ENGRAM_CONFIG`); an unknown word is
`count`, never a load error. Re-run `install.sh` (or `update.sh`) so the installed script is the
one that knows the key; an older script ignores it and keeps ordering by count.

**Capping the embedded query.** The hook's vector leg has 2/5 of `inject.timeout_ms` to embed the
prompt and search Qdrant. On a CPU embedder (bge-m3 on a CPU llama-server runs at about 110
tokens/s) a prompt over roughly 350 characters misses that deadline, the leg reads
`timed out after ...ms`, and the relevance floor logs those memories as `unknown`.
`recall.vector.max_query_chars` truncates **only the text sent to the embedder**: the head of the
prompt, cut on a word boundary (or at the limit when the first `max_query_chars` characters hold
no whitespace), never inside a multi-byte character; the limit counts characters, and
`embed.query_prefix` is added on top of it. The keyword leg, the graph fact read and the
`query` echoed in the answer keep the whole prompt. It applies to the vector leg of the hook
(fast) and of a full `memory_recall`, and to the full recall's native-graph semantic leg, because
all of them embed the query the same way; `wiki_search` embeds its query untruncated (an explicit
tool call has no 1 s deadline). `0` (the default) sends the whole prompt, as before; a value of
about 300 keeps a CPU embedder inside its deadline. A shorter query embeds a little less of the
prompt, so measure the floor (`inject.min_cosine`) again after turning it on.

The legs of a recall run concurrently, so a recall costs its slowest leg. In the hook, the
vector leg and the graph fact read each get 2/5 of `inject.timeout_ms` and the keyword leg 3/5,
so a slow embedder, a stalled Neo4j or a slow disk costs the prompt that leg's results, not the
others'. The hook's keyword leg never makes a prompt wait for the index: a current index
answers; a missing, stale or locked one (200 ms lock wait) is skipped, the store is scanned
(the same BM25 ranking, `legs.keyword: ok (scanned the store: ...)`), and the index is synced
after the answer. If the hook exits before that sync commits, it rolls back and the next recall
(a full `memory_recall` builds it with no deadline) catches up; a first build on a slow disk
measured 14.7 s for 78 memories, and the scan about 60 ms. With the `sqlite` graph the hook
does not create a missing `graph.db` (`legs.graph: fast: the sqlite graph has not been built
yet`); the daemon's graph task builds it.

**Relevance floor.** RRF fuses by rank, so without a floor the hook injects `k` memories on
nearly every prompt, related or not. `inject.min_cosine` sets a floor on the cosine similarity
between the prompt and each memory. The vector leg keeps scores for its top 64 hits, so a memory
found only by the keyword leg is usually scored too. With `floor_mode: shadow` (the default)
nothing changes and each prompt appends a line to `logs/rust-recall-inject/floor.jsonl`:

```json
{"ts": 1764500000, "session": "...", "slug": "-root", "prompt": "<redacted, first 300 chars>",
 "floor": 0.45, "mode": "shadow", "elapsed_ms": 212, "legs": {"keyword": "ok", "vector": "ok", "graph": "fast facts"},
 "facts": 2, "items": [{"file": "a.md", "sources": ["keyword", "vector"], "cosine": 0.61,
 "cosine_at_most": null, "decision": "keep"}]}
```

`decision` is `keep` (at or above the floor), `drop` (below it, or outside the scored window
whose lowest score is below it), or `unknown` (no score: the vector leg failed or timed out, or
the memory is not indexed yet). `enforce` drops the `drop` items before they are injected or
marked seen; `unknown` is always kept. The file is owner-only, rotates to `floor.jsonl.1` at
4 MiB, and is removed after 7 days without a prompt, like the hook's session state. A recall
that errors or times out is logged with `error` instead of `items`. A `min_cosine` outside
(0, 1) is off, and any `floor_mode` but `enforce` is `shadow`: a typo here must not make the
config fail to load, because that turns the hook off. Calibrate per embedding model: the 0.45
figure is bge-m3 on one store (on-topic memories 0.52-0.74, off-topic prompts at most 0.43).

### Graph views: Atlas, the API and the TUI

Atlas, `engram_api.py` and `engram-tui.py` never open the graph. They run `engram-graph-query`
(through `bin/engram_graph_query.py`), which answers for whichever add-on is selected, so their
graph views work on a sqlite box and on a graphiti box. Design: ARCHITECTURE.md 4a-ter.

- **Where the binary is.** `$ENGRAM_GRAPH_QUERY`, else `<ENGRAM_BIN or ~/.claude>/rust/engram-graph-query`;
  nothing else is tried. Atlas loads the helper from `ENGRAM_BIN` only. If either is missing or
  older than the helper, the view says so and `install.sh` is the fix (see below). There is no
  fallback to reading `graph.db`.
- **Scope.** Every read names stores, and each store is read as its owning tenant. A store no
  tenant owns is not queried: it is `unknown` on the Atlas map and `graph_scope: false` on the
  Pending page, with no warning. With no `tenants:` block every store is owned by the legacy tenant
  and is queried.
- **`GET /api/graph/stats`** (the one-store API and, through it, Atlas): `?scope=store` (the default)
  is the active store, `{episodes, entities, facts, addon, scope: {tenant, slug, granularity}}`;
  `?scope=all` sums every store on disk (`totals`, `stores`, `skipped`) and answers 503
  `graph unavailable: <why>` when any store could not be asked, never a partial sum.
  **Behaviour change:** the default used to be every store in the graph file, and is now one store.
  On graphiti the count is the tenant's whole Graphiti group (`granularity: tenant`), live facts only.
  `?scope=all` restores a whole-install total, with `entities` summed per store (sqlite) or per tenant
  (graphiti) and rows no tenant owns left out. `GET /api/graph/neighbors` is scoped the same way
  (on graphiti: live edges of the tenant's group, at most 50, ordered). `/api/health` reports the
  selected add-on name under `graph` (it was the literal `sqlite`); it has no `neo4j` key.
- **Atlas memory-map coverage** is `indexed`, `unindexed`, `stale` (edited since the sync: the file's
  sha256 against the writer state, or its mtime against the sync time where only that is recorded),
  `incomplete` and `unknown`. `incomplete` means the graph has a record of the memory but not its
  content: on graphiti an episode the writer's state calls done but the group lacks (`graph_maint
  --reinsert-missing` repairs it), on sqlite a memory row without its sync marker. **Change:** on
  sqlite that row used to be drawn `stale`. On the Pending page a graphiti `incomplete` file is not
  counted as pending (the state calls it done); a sqlite one is, because it has no marker.
  `unknown` means no tenant owns the store or the graph could not be asked (the snapshot then carries
  a warning). The stale count is live for every store; where neither a sha nor a sync time is
  recorded it is reported as `stale_unmeasured` and never counted as stale.
- **Time budgets.** The map's graph read has the snapshot's 15 s cache. The Pending page's read has a
  4 s budget and a 15 s cache, so its 5 s poll asks the graph at most once per 15 s. The TUI's has
  3 s. The binary's own budget is `--timeout-ms` (default 10 000); on graphiti each request
  also keeps `recall.timeout_ms` (floor 250 ms, default 15 000). Neo4j down, or a request over
  budget, is a warning and `unknown` coverage, never a zero.
- **The TUI** reads the active store: `N memories, E entities, F facts (<addon> graph[, tenant-wide])`.
  An installed `engram_tenant.py` that predates `pinned_slug` makes it exit with instructions when
  `engram.env` pins a store, instead of a traceback; re-run `install.sh`.
- **Atlas is deployed by hand.** `install.sh` does not install, build or restart it. Atlas serves
  only the `atlas/dist` of the checkout whose `atlas_api.py` the unit runs (the unit's `ENGRAM_UI_DIR`
  is overridden). The installer warns, and changes nothing, when an `engram-*.service` unit runs an
  `atlas_api.py` outside this checkout's `atlas/`, or when `atlas/dist/index.html` is missing: repoint
  `ExecStart` (keep its `ENGRAM_BIN` and `ENGRAM_GRAPH` lines), run `cd atlas && npm ci && npm run build`,
  `systemctl daemon-reload`, restart the unit, and reload open browser tabs.
- **Upgrade order.** `install.sh` places the Python files before the Rust binaries; a Python helper
  that finds an older binary says "re-run install.sh" and answers nothing, so the views are
  unavailable rather than wrong. After an install, restart `engram-api` first (a running pre-2.0 API
  accepts a graph-add-on change with no confirmation), then Atlas.

### The neo4j add-on

```yaml
addons:
  graph: neo4j                   # or graph.backend: native (the 1.4 spelling)
graph:
  neo4j_uri: bolt://127.0.0.1:7687
  neo4j_http_url: ""             # required for a non-loopback server, e.g. https://neo.example:7473
  neo4j_user: neo4j
  neo4j_database: neo4j
  # neo4j_password, or NEO4J_PASSWORD, or NEO4J_PASSWORD= in <graph dir>/.env
```

engram's own graph (the one `sqlite` keeps in `graph.db`) in a Neo4j server, for a graph several
hosts share. It is the 1.4 `native` backend brought back as an add-on:

| | |
|---|---|
| Build | the `neo4j` Cargo feature (`cargo build -p engram-app --features neo4j`); `install.sh` adds it when the config selects `neo4j` or `native`, and `./install.sh --graph-addon neo4j` writes `addons.graph: neo4j` into a fresh `engram.yaml`. No venv, no Docker, no extra crate: the transport is the HTTP client every build already has. |
| Server | yours. The installer starts nothing. Any Neo4j 5 answering the HTTP transaction endpoint; a non-loopback server needs `graph.neo4j_http_url` (the derived endpoint is plain `http://`, loopback only). An empty password refuses to open, before any request. |
| Model | the 1.4 labels and properties: `EngramMemory {tenant, slug, file, ...}`, `EngramFact`, `EngramTriple`, joined by `HAS_FACT` / `HAS_TRIPLE`. A graph 1.4 wrote is read as it is (its orphaned, retired facts are never read) and its commit markers count, so nothing is re-extracted; `engram-graph-to-sqlite` copies a graph written here. Not written any more: `EngramEntity` and its `MENTIONS` / `SUBJECT` / `OBJECT` edges (nothing read them). A retired fact or triple is deleted, as SQLite deletes the row. |
| Writer | `engram-native-graph-sync`, the daemon's graph task, exactly as for sqlite (same argv, same `daemon.graph_sync_limit`). Each write is one transaction. The first write of a sync creates three lookup indexes if they are missing (`engram_memory_key`, `engram_fact_key`, `engram_triple_key`). |
| Recall | identical to sqlite: the same legs and fusion, and the same ranking code (the conformance suite pins it). Facts are scored in Rust, so no vector index or `vector.*` function is needed; semantic recall reads every live, embedded fact of the store per query, which is the price of the shared server. Reads use the recall deadline (`recall.timeout_ms`, at least 250 ms); writes 120 s. |
| Scope | `(tenant, slug)` in every statement, like sqlite (`scope:slug`). |
| `memory_recall` | described as "keyword index, vector search and the Neo4j graph, fused". |
| Not here | the Graphiti tools (`memory_search_facts` etc.): those are the graphiti add-on. A graph that Graphiti wrote is not read by this add-on (it has no `Engram*` nodes); select `graphiti` for it. |

Switching between `sqlite` and `neo4j` copies nothing: the other graph starts as it is (empty on a
new server) until the sync fills it. To carry the graph over, copy it with `engram-graph-copy`
(below), or let the sync rebuild it.

### Copying a graph: `engram-graph-copy`

```bash
engram-graph-copy --from graphiti|neo4j|sqlite --to neo4j|sqlite --slug <store> [--tenant <t>]
                  [--from-db PATH] [--to-db PATH] [--keep-embeddings] [--allow-empty]
                  [--dry-run] [--json]
```

Copies one store's graph from one add-on to another, **never writing to the source**, and then
proves the copy: it reads the destination back and compares a manifest (memories, facts, embedded
facts, triples, and a SHA-256 over every row, sorted) with the source's. Any difference fails the
command. `--slug` is required (a copy always names its store); the tenant is the slug's owner, as
for every CLI, and a slug of another tenant is refused.

| End | What it is |
|---|---|
| `sqlite` | `<engram home>/index/graph.db`, or `--from-db` / `--to-db`. A source file is opened read-only and must exist; a destination file is created if missing. SQLite to SQLite needs two different files. |
| `neo4j` | engram's native model in the Neo4j the `graph.neo4j_*` keys name. Reading needs nothing; writing needs a build with the `neo4j` feature (otherwise refused with the rebuild hint). Neo4j to Neo4j is refused: copy through SQLite. |
| `graphiti` | the same Neo4j read as a Graphiti graph (source only). See below. |

The destination's scope is **replaced** in one transaction (SQLite) or one request (Neo4j), so a
re-run is safe. A neighbour list keeps its order across a copy. The command refuses:

- an empty source, unless `--allow-empty` (which then empties the destination's scope);
- `--from neo4j` on a scope with no `EngramMemory` whose group holds Graphiti episodes ("this is a
  Graphiti graph; copy it with --from graphiti"). `engram-graph-to-sqlite` now refuses the same
  case instead of producing an empty copy;
- a Neo4j fact read that does not add up to the fact count (a page cut short, or a graph changing
  during the read).

**From Graphiti.** The read is store-driven, with the 1.4 bootstrap's rules:

- Only the store's files are considered, and a file is copied only when one of its tenant group's
  episodes ingested **exactly its current bytes** (`Episodic.source_md`). An episode of an older
  version never seeds it, so superseded facts from it never arrive. Edited files and files no
  episode ingested are skipped and listed (`skipped.edited`, `skipped.not_ingested` in `--json`).
- A copied memory gets that episode's facts (`RELATES_TO.fact`, with the endpoint names as
  subject and object and the relation name as `legacy_name`). A superseded edge (`invalid_at` or
  `expired_at`) is copied as history; when a claim exists both live and superseded, the live copy
  wins. Graphiti's entities, `MENTIONS` and `LINKS_TO` are not copied, and its free-text relations
  are not native triples, so a copied memory has none.
- Everything is redacted as the native sync redacts (name, description, body, and each fact's
  text, endpoints and relation name). A redacted fact loses its vector.
- Graphiti's fact embeddings are carried only with `--keep-embeddings`, which is right only when
  Graphiti's embedder is the model `embed:` names. A memory whose every fact kept its vector is
  copied **committed** (the native sync's own freshness key, so the sync finds it current and does
  not re-extract it); any other memory is copied without the marker and the sync re-extracts it
  (and its triples) when it runs.

Typical uses: `--from graphiti --to sqlite` to leave Graphiti, `--from sqlite --to neo4j` to share
a graph, `--from neo4j --to sqlite` to come back (`engram-graph-to-sqlite` still does that one,
checked by counts). Copying selects nothing: switch `addons.graph` yourself afterwards.

### The graphiti add-on

`addons.graph: graphiti` keeps the Graphiti knowledge graph (Neo4j, the old `graphiti_compat`
backend) as the graph. It is **opt-in and off in a default build**: the `graphiti` Cargo feature
(`engram-app/graphiti`) compiles the Rust read side and the recall mode, and the Python writer
and tools are installed under `~/.claude/graph/`. A SQLite install is unaffected: the feature adds
no dependency, and with it off nothing here runs.

| Piece | What it is |
|---|---|
| Writer | `graph/graph_sync.py --insert` (extraction through `engram_llm`, then `memory_graph_insert.py`), run by the daemon's `graph` task in the add-on venv. Changed memories are refreshed with `graph/graph_maint.py --refresh-changed --apply`. `engram-native-graph-sync` refuses a graphiti selection (`graph add-on 'graphiti' is not written by this tool; its writer is graph/graph_sync.py`) and never runs under it. |
| Full recall (`memory_recall` / `memory_recall_hybrid`) | the Python child `graph/memory_graph_recall.py --json --json-full`, in the add-on venv. In this mode the keyword and vector legs read `disabled: the graphiti add-on returns Graphiti's own ordering`, the result is Graphiti's order (no RRF), and the recall **fails closed**: if the graph leg does not answer, the call is an error (`Graphiti recall is unavailable: <why>`), not a partial answer. With `recall.graphiti_fuse: true`, Graphiti's ranking (asked for `k * 2` records) is instead one RRF voter with the keyword and vector legs, so a memory Graphiti has not extracted yet is still found, and a failed Graphiti leg degrades to the local legs with the reason in `legs.graph`. |
| Prompt hook (fast mode) | one Cypher read, natively in Rust over Neo4j's HTTP endpoint: facts of the entities whose name equals a query token (up to 32 tokens of 4+ characters, stopwords removed), live facts only. |
| MCP tools | `engram-graph` (`graph/mg_mcp_server.py`): `memory_search_facts`, `memory_neighbors`, `memory_stats`, registered by the installer. |
| Neo4j | `graph/docker-compose.yml`: `neo4j:5.26-community`, container `memgraph-neo4j`, bound to `127.0.0.1:7474` (HTTP) and `127.0.0.1:7687` (Bolt). |
| On disk | everything lives under `~/.claude/graph/`: the scripts, `venv/`, `.env`, `state/`, `neo4j/data`, and `export/<tenant>/` (written by the daemon's `export` task only when `daemon.graphiti_export: true`, off by default: a verbatim copy of every memory in the tenant's group, as a git repo with one commit per changing run; it is a derived copy and safe to delete) |

**Install.** On a fresh box: `./install.sh --graph-addon graphiti` (or `ENGRAM_GRAPH_ADDON=graphiti`)
writes `addons.graph: graphiti` into the new `engram.yaml`. An existing `engram.yaml` is never edited:
if it selects something else the installer exits 2 and changes nothing, so set `addons.graph:
graphiti` yourself and re-run. `--graph-addon neo4j` is the neo4j add-on's
install (see "The neo4j add-on"). With graphiti selected the installer, in this order:

1. builds the binaries with the `graphiti` feature (see "The installer and the Rust build");
2. runs its hard stops before placing any file (below);
3. places `graph/*.py`, `extract_spec.md` and `requirements.txt` into `~/.claude/graph/` (and
   `docker-compose.yml` only when it differs) **before** it copies the Rust binaries: a new binary
   refuses a recall reply without the `contract` key, an old one ignores it, so an install that
   stops half way leaves new scripts with old binaries, which works;
4. creates `~/.claude/graph/.env` (`NEO4J_PASSWORD=<random>`, mode 600), only when both `.env` and
   `neo4j/data` are absent (Neo4j applies its password only to an empty data directory);
5. builds the venv with `uv`: absent, `uv venv --python 3.12` then `uv pip install -r
   graph/requirements.txt`; present and matching the pins (a metadata-only probe), nothing; present
   and not matching, `uv pip install -r` only. It never runs `uv venv` on an existing directory,
   never `pip`, `uv pip sync`, `--upgrade` or `--clear`, and never deletes `graph/{neo4j,state,venv,.env}`;
6. starts Neo4j with `docker compose` (a no-op when running; `--no-start-services` only prints how);
7. registers the `engram-graph` MCP server with `claude mcp add --scope user` (only when none is
   registered) and checks `hermes mcp list` for it; it never rewrites an existing entry or a Hermes
   profile. `claude mcp` follows `CLAUDE_CONFIG_DIR`: when that is set the installer says where it
   registers and warns that an entry in `$HOME/.claude.json` is not seen by that run.

Hard stops (exit 1, nothing placed; `ENGRAM_RUST_BUILD=best-effort` turns each into a warning: a
failed build keeps the installed binaries, and a footprint stop skips the venv, Neo4j and MCP steps): the row is still not compiled after the second build;
`unknown_keys` under `addons:`; the engram home is not `$HOME/.claude` (the Python scripts resolve
`~/.claude` themselves); `graph/venv` exists but `bin/python` is not executable; the venv is absent
or fails the probe and `uv` is not on `PATH`; `graph/.env` is absent while `graph/neo4j/data`
exists (put the existing password in `.env`). A missing Docker is a warning. With
`ENGRAM_RUST_BUILD=skip` there is no binary to ask: the selection comes from `bin/engram_addons.py`,
the Python footprint is still installed, and the installer warns that the binaries were not verified.
An add-on other than graphiti retires a registered `engram-graph` Graphiti MCP entry, as before; an
unreadable or unknown selection touches nothing.

**Credentials and the two transports.** The Rust read side talks to Neo4j over HTTP, the Python
scripts (writer, recall child, MCP server) over Bolt, and the two do **not** resolve credentials the
same way.

- Rust (prompt-hook graph leg, health): per field the environment wins (`NEO4J_URI`,
  `NEO4J_DATABASE`, `NEO4J_USER`, `NEO4J_PASSWORD`, `NEO4J_HTTP_URL`), then `graph.neo4j_*` in
  `engram.yaml`, then `NEO4J_PASSWORD=` in `~/.claude/graph/.env`.
- Python: the URI is `NEO4J_URI`, else `graph.neo4j_uri`, else `bolt://127.0.0.1:7687`. The user is
  `NEO4J_USER` or `neo4j`, and only the environment is read (`graph.neo4j_user` is ignored). The
  password is `NEO4J_PASSWORD` or `NEO4J_PASSWORD=` in `~/.claude/graph/.env`, never
  `graph.neo4j_password`. The database is always the default one (`graph.neo4j_database` is ignored).

So keep the password in `~/.claude/graph/.env` (the installer writes it there, and the Neo4j container
is created with it) and leave `graph.neo4j_password`, `graph.neo4j_database` and `graph.neo4j_user`
unset under graphiti: a value in `engram.yaml` would make Rust authenticate with a different
password, database or user than the Python writer, and the prompt-hook graph leg would fail while the
writer keeps working. Only `graph.neo4j_uri` (and `graph.neo4j_http_url` for a remote host) is meant
to be set in `engram.yaml`. The HTTP endpoint is derived from a loopback `neo4j_uri`
(`bolt://127.0.0.1:7687` gives `http://127.0.0.1:7474/db/neo4j/tx/commit`). A remote Neo4j needs
both `graph.neo4j_uri` and an explicit `graph.neo4j_http_url` (use `https://` unless the network is
trusted: the credentials are basic auth); the installer warns when the URI is not loopback and the HTTP URL is empty.
An empty password refuses to open (`no Neo4j password (set NEO4J_PASSWORD or <graph dir>/.env)`).
Paths: `ENGRAM_GRAPH` is the add-on directory (default `<engram home>/graph`) and
`ENGRAM_GRAPH_PYTHON` its interpreter (default `<graph dir>/venv/bin/python`). There is no `python3`
fallback: a missing venv fails the leg with `graphiti: the add-on venv is missing (<path>); run
install.sh`. The recall child gets `ENGRAM_CONFIG` pointing at the config the binary loaded, and
runs under `recall.timeout_ms` (never less than 250 ms).

**Tenancy.** Graphiti partitions by `group_id`, which is the tenant (the legacy tenant is the group
`canonical`); its `Entity` nodes carry no store slug, so the add-on advertises `scope:tenant`, not
`scope:slug`. Two consequences are guarded or documented:

- *Prompt hook, untenanted.* On a config with no `tenants:` the legacy graph is one group built
  from the pinned store, so any other store would be handed that project's facts. The fast path
  therefore refuses, before it connects, unless the config is tenanted or the store is the pinned
  one (`engram.env`), and says so in its leg status: `fast: the graphiti add-on scopes by tenant
  only; untenanted, its facts serve only the pinned store`. Add-ons that scope by slug are not guarded.
- *Entities are merged per store, not per group.* One group can hold several `Entity` nodes with the
  same name (two stores of one tenant share names but not nodes). Reads return the **union**: a name
  matches every same-named node, `memory_neighbors` and the fast path return all their live facts, and
  `memory_stats` counts nodes, so a name in two stores counts twice. That is why `entity_resolution`
  means exact-name merging **within one store** only.

**What changes at cutover from the 1.x `graphiti_compat` hook.** The prompt hook's fact query now
takes up to 32 query tokens after the stopword filter (the deployed 1.x hook took the first 6),
applies the tenant guard above, and returns only live facts: an edge with `invalid_at` or
`expired_at` set is skipped (the deployed query returned them).
`temporal` therefore means that edges carry `valid_at` / `invalid_at` and reads honour them; the
restored writer never sets `invalid_at`, so it does not detect supersession by itself.

**Contract.** The recall child must answer with `{"contract": 1, "records": [...], "neighbours":
[...], "group": "<tenant>"}`. A bare array (a script older than the contract) or a reply without
the field is refused (`... out of step, re-run install.sh`), and a `group` that is not the tenant that
was asked for is refused too. New scripts with an old binary work (the extra key is ignored); a new
binary with an old script fails closed. The version is `GRAPH_CONTRACT_VERSION` in
`crates/engram-addons` and `bin/engram_addons.py`, pinned equal by `tests/fixtures/addon_aliases.json`,
which also pins the footprint (feature, venv dir, requirements, compose file, service key) that the
registry row, `install.sh` and the daemon each repeat.

**The daemon under graphiti.** Selected by `addons.graph` (or `ENGRAM_GRAPH_BACKEND`), through
`bin/engram_addons.py`, independently of the Rust feature:

- `graph` runs `graph_sync.py --insert --slug S [--tenant T] --limit N` per store in the add-on venv,
  and when it reports changed memories runs `graph_maint.py --refresh-changed --apply` and a second
  insert. `N` is `daemon.graph_sync_limit` when positive, else **25**, unlike the SQLite sync (where
  unset means every pending memory): the writer extracts every pending memory before it inserts any, so
  a run killed by `daemon.task_timeout_seconds` while extracting commits nothing.
- `export` runs `graph_sync.py --export --verify` and `reconcile` runs `graph_sync.py --reconcile`,
  once per tenant (both operate on the tenant's whole group), default interval 79200 s like the other
  daily tasks. They are restored from the 1.x line and gated on graphiti: under any other selection
  they are a **permanent skip** (stamped, silent), not a failure. `reconcile` reports facts the graph
  marks superseded, which stays empty while the writer never sets `invalid_at`.
- **`daemon.graphiti_export`** (bool, default `false`) is the opt-in for `export`. Off (or unset, or
  anything but a literal `true`), `export` is a **permanent skip** (stamped, never a failure) that
  logs `export: graphiti export is off; set daemon.graphiti_export: true to enable` and runs nothing:
  no child process, no directory, no git repo. `reconcile` is unaffected. **What turning it on
  writes:** every run rewrites a **verbatim copy of every memory in the tenant's Graphiti group**
  (each stored `.md`, byte for byte, secrets and private notes included) into
  `~/.claude/graph/export/<tenant>/` (plain `~/.claude/graph/export/` when there is no tenant),
  `git init`s that directory on the first run, and makes **one git commit per run that changed
  something**, so the history keeps every past version and grows without bound. Nothing leaves the
  machine, but it is a second plaintext copy of the whole store under `~/.claude/graph/`, so enable it
  only when you want that copy. It is derived data: deleting `export/<tenant>/` loses nothing. After writing, the run
  reports drift (`--verify`): it compares the group's episodes with the **union of every memory file
  of every store the tenant owns** (`tenants.<name>.slugs`; with tenancy off, every store under
  `~/.claude/projects/`), the same rule `graph_maint.py` uses, and prints
  `[verify] identical=N differ=N live-missing=N`. `live-missing` therefore means a memory that is in
  the graph but in none of the tenant's stores.
- Under graphiti each of the three defers (returns failure, nothing runs) when the footprint is missing
  (`graph: addons.graph selects graphiti, but its Python footprint is not installed here (<graph
  dir>/venv, graph_sync.py); run install.sh`) or when Neo4j is down (a TCP probe of `NEO4J_URI`, else
  `graph.neo4j_uri`). The daemon never falls back to `sys.executable` or the SQLite sync.
- `health` adds `neo4j: true|false` when graphiti is selected.

**Not covered.** `engram-graph-to-sqlite` is never the answer for a Graphiti graph (it copies only
native `Engram*` graphs, and now refuses a Graphiti one); `engram-graph-copy --from graphiti` is
(see "Copying a graph"). The installer does not edit an existing `engram.yaml`, an existing
`~/.claude.json` or any Hermes profile. The opt-in live tests (`tests/test_graphiti_live.py`,
`crates/engram-graph/tests/graphiti_live.rs`, workflow `graphiti-live.yml`) need a throwaway Neo4j
named by `ENGRAM_TEST_NEO4J_HTTP` (plus `ENGRAM_TEST_NEO4J_PASSWORD`); they skip without it and
refuse the default ports 7474/7687 and any non-empty database.

## Auto-recall (the prompt hook)
`rust/engram-recall-hook` runs on every prompt and injects the memories that
match it, so recall does not depend on Claude remembering to call a recall tool. The
installer merges it as a `UserPromptSubmit` hook; `recall.inject.enabled: false`
silences it without unmerging.

It is built to be cheap and quiet:
- **names + one-line descriptions only** — never memory bodies;
- **once per session** — a memory (or graph fact) already injected in this session is
  never injected again, state in `~/.claude/logs/recall-inject/<session_id>.json`,
  swept after 7 days. This is what stops a long session from re-paying for the same
  memories on every prompt;
- **~0.2s, one static binary** — `engram-recall-hook` (Rust) ranks from a persistent SQLite
  keyword index, asks Qdrant over HTTP and reads the SQLite graph, so it needs no venv and
  no daemon;
- **fail-open** — any error prints nothing and exits 0. To find out *why* it was
  quiet: `echo '{"prompt":"...","session_id":"dbg"}' | ~/.claude/rust/engram-recall-hook`, or `engram-recall --fast "..."`.

A prompt shorter than 25 characters, or starting with `/` or `!`, is skipped.

## Recall health (the observe add-ons)

```yaml
addons:
  observe: [log, prometheus]     # default: none (off). log | prometheus | none
```

The recall hook can degrade without anyone noticing: with the vector leg timing out, the hook
still answers from the keyword and graph legs, and the only trace used to be the shadow floor
log, where "unknown" decisions piled up. The `observe` add-ons make that visible. Both are off
unless `addons.observe` lists them, so an install that never mentions the key behaves exactly as
before (no telemetry file, no `/metrics`).

`addons.observe` is a **set** of names, not a selection (`graph`) or a mode (`wiki`): each
listed add-on is on, independently. A YAML list is the normal spelling; one name or a
comma-separated string (`log`, `"log, prometheus"`) works too. Nothing is on for: the key absent,
null, `[]`, a blank string, `none`, `false` and the YAML 1.1 words `no` / `off` (matched exactly:
`Log` is not `log`). A name that is not an observe add-on loads and is ignored, and
`engram-app addons list` reports it, as it does for `addons.wiki`: a typo must not make the config
fail to load, because that turns the recall hook off. `prometheus` without `log` is reported too
(it has nothing to read). An engram older than 2.1 lists `observe` under "unknown keys" and
ignores it.

| add-on | does | needs |
|---|---|---|
| `log` | appends one JSON line per recall to `<log dir>/observe/recall.jsonl` | nothing |
| `prometheus` | serves `GET /metrics` (Prometheus text) on `engram-app`, derived from that log | `log`, and `engram-app` running |

### The `log` add-on

The log directory is `ENGRAM_LOG_DIR` when set (the one the daemon and the Python tools use),
else `<engram home>/logs`. Every recall appends one line: the prompt hook (`source: hook`, fast
mode), the MCP tools `memory_recall` / `memory_recall_hybrid` (`mcp`) and `GET /api/v1/recall`
(`api`), both full mode. `engram-recall` on the command line does not log.

```json
{"v":1,"ts":1733400000,"source":"hook","mode":"fast","outcome":"ok","tenant":"work","slug":"-root",
 "prompt_chars":812,
 "legs":{"keyword":{"status":"ok","ms":12,"hits":8},
         "vector":{"status":"timeout","ms":1000,"hits":0,"reason":"timeout"},
         "graph":{"status":"ok","ms":40,"hits":3}},
 "fused":4,"results":4,"scored":0,
 "floor":{"min_cosine":0.45,"mode":"shadow","kept":0,"dropped":0,"unknown":4},
 "injected":3,"injected_facts":2,"total_ms":1003,"budget_ms":2500}
```

- `outcome` is `ok` (it answered; read the legs for what failed), `timeout` (the hook's whole
  `recall.inject.timeout_ms` ran out: no `legs`, because nothing came back) or `error` (the
  recall failed outright; `error` then holds a closed code: `store`, `tenant`, `config`,
  `graphiti`, `timeout` or `other`).
- A leg's `status` is `ok`, `timeout` (its own deadline: 2/5 of the hook budget for vector and
  graph, 3/5 for keyword), `error` (it failed, or answered degraded), `skipped` (nothing to do:
  no usable query words, the SQLite graph not built yet, a scope it must not serve) or `disabled`
  (`vector_store.enabled: false`, or Graphiti's own ordering replaced the local legs). `reason`
  appears for `timeout` and `error` only, from a closed list: `timeout`, `unreachable`, `auth`,
  `addon`, `degraded`, `store`, `http`, `database`, `embedding`, `other`. `ms` is the leg's own
  latency and `hits` what it returned (files; plus facts for the graph leg).
- `fused` is how many files survived the fusion, `results` how many were read from the store and
  `scored` how many of those carry a cosine. `floor` is present when `recall.inject.min_cosine` is
  set (the hook only); it counts the floor's verdicts per memory, in shadow and enforce mode, before
  anything is dropped. `injected` and `injected_facts` are what reached the model (for MCP and API
  recalls, what the answer holds); `total_ms` is the caller's latency and `budget_ms` the hook's.
- **Never in the file:** the prompt (only `prompt_chars`, its length in characters), memory names,
  descriptions, bodies, facts, file names, or the text of an error (an error can echo the query;
  only the closed `reason` survives). Tenant name and store slug are identifiers, not content.

Writing is best effort and built to cost the hook nothing: one `write(2)` of one line to an
`O_APPEND` file after the injection has been printed, no fsync, every failure (no directory, full
disk, read-only mount) swallowed. The file is mode 0600 in a 0700 directory and rotates to
`recall.jsonl.1` past 8 MiB, so it holds between 8 and 16 MiB (tens of thousands of recalls); the
daemon's `logs` task only touches `*.log` and leaves it alone. The schema only ever gains
fields; `v` bumps for a change a reader cannot ignore.

Atlas reads it: **Recall health** in the navigation (`GET /api/atlas/recall-health?window=24h`,
windows `30m`, `6h`, `7d`, ... up to 30 days) shows recalls and recalls per hour, per-leg p50/p95
latency, timeout and error rates, the share of relevance-floor decisions that were `unknown`, the
commonest failure and a time series. Without a log (the add-on is off, or nothing was recalled in
the window) it answers `available: false` with a hint saying which.

### The `prometheus` add-on

`GET /metrics` on the engram HTTP API (`engram-app`, `127.0.0.1:8787` by default) answers
Prometheus text exposition 0.0.4. It sits behind **the same bearer token as every other route**
except `/healthz`; a scraper sends it:

```yaml
scrape_configs:
  - job_name: engram
    static_configs: [{targets: ["127.0.0.1:8787"]}]
    authorization: {credentials_file: /root/.claude/engram-api.token}   # <engram home>/engram-api.token
```

While `addons.observe` does not list `prometheus` the route answers 404 with a hint (the config is
read on every request, so no restart is needed). Series, all derived from the log:

| metric | type | labels |
|---|---|---|
| `engram_recalls_total` | counter | `source`, `mode`, `outcome` |
| `engram_recall_leg_total` | counter | `leg`, `status` (every leg x status is present, zero included) |
| `engram_recall_leg_duration_seconds` | histogram | `leg` (only recalls where the leg ran) |
| `engram_recall_duration_seconds` | histogram | `source` |
| `engram_recall_injected_memories_total`, `engram_recall_injected_facts_total` | counter | |
| `engram_recall_floor_total` | counter | `decision` (`kept`, `dropped`, `unknown`) |
| `engram_observe_log_enabled` | gauge | 1 when `log` is on |
| `engram_observe_log_parse_errors_total` | counter | |

Why the log and not in-process counters: the recalls worth counting happen in other processes.
The hook is a one-shot process per prompt and the MCP server one per session, so a counter inside
`engram-app` (the only long-lived process) would see none of them; the log is the one place every
recall already lands. `engram-app` keeps a byte offset into it and folds each scrape's new lines
into cumulative counters, so a scrape costs the lines written since the last. The first scrape
after a start reads what the retained log holds; a restart is an ordinary counter reset. A line
written while a rotation happens between two scrapes can be missed, so scrape more often than the
log rotates. Label values come from closed sets (anything else is `other`), so a corrupt line cannot
add series.

## Graph file
`~/.claude/index/graph.db` holds the graph (see above). `ENGRAM_GRAPH_DB` points the readers
and the writer at another file. There is no graph service to start and no password. (Under
`addons.graph: graphiti` the graph is Neo4j instead and this file is not used; see "The graphiti
add-on".)

## Codex CLI

engram serves OpenAI's Codex CLI as a second client beside Claude Code. The
installer wires it whenever `codex` is on `PATH` (`--codex` / `--no-codex` to
force either way); `bin/engram_codex.py` does the work and can be re-run alone:

```bash
python3 ~/.claude/engram_codex.py install     # idempotent; also the updater
python3 ~/.claude/engram_codex.py status      # ✅/❌ per piece, exit 1 if anything is off
python3 ~/.claude/engram_codex.py uninstall   # MCP entry, hook, AGENTS.md block
```

What it writes, all under `$CODEX_HOME` (default `~/.codex`):

| Piece | Where | Notes |
|---|---|---|
| `engram-rust` MCP server | `config.toml` (`codex mcp add`) | `engram-mcp --nearest-store`, with its own `ENGRAM_BIN`/`ENGRAM_CONFIG`; `default_tools_approval_mode = "writes"` |
| Prompt recall hook | `hooks.json` → `UserPromptSubmit` | `engram-recall-hook --nearest-store --interactive-only`; trusted via `hooks.state` |
| Usage notes | `AGENTS.md`, between `engram:begin`/`engram:end` markers | how recall works and how to save a memory |

Things that differ from Claude Code, each for a reason:

- **The store comes from the nearest claimed ancestor (`--nearest-store`).**
  Claude Code keeps a store per project directory, so its cwd *is* a store.
  Codex has no such directory and runs sessions anywhere, so a session in
  `/root/work/api/src` resolves to the deepest directory at or above it whose
  slug a tenant claims (`-root-work-api`, else `-root-work`). The session
  directory itself may match any store; an *ancestor* never matches when it is
  `$HOME` or a single-component path (`/root`, `/tmp`). Those are catch-alls,
  and adopting them would hand every unassigned project the home store, where
  Claude Code in the same directory is refused. Codex starts MCP servers in the
  session directory, so the MCP server and the hook resolve the same store.
- **No recall in `codex exec` (`--interactive-only`).** Codex fires the prompt
  hook for automated runs too (review gates, advisors, other agents). The hook
  reads the session's `session_meta` from `transcript_path` and injects only into
  `cli`/`vscode` top-level sessions.
- **Hook trust.** Codex silently skips a hook nobody has trusted, and trust is
  pinned to a hash of the hook definition. The installer asks `codex app-server`
  for the hook's key and hash (`hooks/list`) and persists trust through it
  (`config/batchWrite`). Any edit to `hooks.json` voids it: `status` reports
  that, and `install` re-trusts. Without the app-server, trust it with `/hooks`
  inside Codex.
- **Approval mode `writes`.** `engram_codex.py` sets it in the MCP registration
  (`default_tools_approval_mode`); `engram-mcp` does not. Codex otherwise asks before
  every MCP call, and refuses them outright under `codex exec`. `engram-mcp` marks
  its tools (`memory_recall`, `memory_recall_hybrid`) `readOnlyHint`, which `writes`
  mode runs without a prompt, so recall never prompts.
- **Only the Rust MCP server is registered.** The optional Python `engram-vector`
  server takes a fixed `ENGRAM_TENANT`, which under Codex would read one
  identity's index from every project.

### Learning from Codex sessions

```yaml
harvest:
  codex:
    enabled: true            # off by default
    # home: ~/.codex
    # sources: [cli, vscode]
```

The pipeline's harvest stage then also runs `memory_harvest.py --source codex`:

- **Which sessions.** Interactive, top-level sessions only: `session_meta.source`
  must be in `sources` and `thread_source` must be `user`, so `exec` runs,
  subagents and guardian reviews are never read.
- **Which text.** The user's and assistant's messages from the event stream.
  Tool output, reasoning, and the injected AGENTS.md and environment context are
  never segments.
- **Where it goes.** Each session is staged into **its own store's** `.staging/`,
  chosen by the same nearest-claimed-store rule. A session under no claimed store
  is skipped, never dumped into the default store.
- **State and graduation.** Watermarks share `logs/harvest/state.json` under
  `codex/<file>` keys. Stage ② graduates every store Codex has staged into
  (`memory_harvest.py --codex-stores`), and those candidates carry
  `harvest.client: codex` into their provenance line.

## Tenants: agent identities

A **tenant** is one agent's world — the memory stores it owns and, optionally, the
Obsidian vault it reads. The point is isolation: a `work` agent must never recall a
`homelab` memory or wiki page.

```yaml
tenants:
  work-company-x:
    slugs: ["-root-MJSV", "-root-dsec-lab"]   # memory stores it owns
    vault: /vaults/work                        # absolute; optional
    agent_subtree: _agent                      # the only agent-writable path
    extract_facts: false                       # LLM facts per wiki section
  homelab:
    slugs: ["-root", "-root-ASCP"]
    vault: /vaults/homelab
```

**An absent block means tenancy is off**, and engram behaves exactly as before: one
shared collection, the single legacy graph tenant, the slug resolved the
usual way. That is the default and the upgrade path.

### The identity follows the store

**Where a store can be named, the identity is determined.** The slug→tenant mapping
is operator-declared and total, so naming a store has exactly one right answer and
no way to pick wrongly. `engram-index --slug -root-MJSV` writes mjsv's collection
because that *is* mjsv's store.

This is not a convenience. The prompt hook and the MCP server are registered once
in `settings.json`, and the save path fires `engram-index --slug <slug>`
backgrounded with its output discarded — a host with four identities needs all four
served from those fixed call sites. A hard-coded `--tenant` there could serve one,
and requiring the flag did not make anything safer: it made memories silently stop
being indexed.

`--tenant` is therefore needed only where no store can be determined, and acts as a
cross-check when both are given (a slug belonging to another identity is still
refused). Two places genuinely need it:

- **`engram-app`** — one identity per process, with no project directory to derive
  from. A service's working directory, and even its `$HOME`, say nothing about which
  agent it belongs to; the shipped unit sets no `HOME` at all, so the derived store
  there was `-`, the slugification of `/`. `install.sh` writes `ENGRAM_TENANT` into
  `~/.config/engram/daemon.env` when a tenant owns the install's slug.
- **the daemon's children** — it passes `--tenant` and `--slug` explicitly, once per
  store, so one tenant's unreachable backend cannot stop the others.

**A store no tenant claims is refused, never adopted.** That is the half of the rule
that keeps "the identity follows the store" from becoming "the identity is whatever
is nearby". And there is still no default *tenant*: `Tenant::resolve` refuses an
absent one even when exactly one is configured, because "obviously the only one" is
how a default gets established that becomes silently wrong the day a second identity
appears.

### How the boundary is enforced

| Layer | Mechanism |
|---|---|
| Qdrant | A collection per tenant (`engram_memory__<name>`, `engram_wiki__<name>`). The name comes from the resolved tenant, so reaching another identity's vectors means *naming* its collection rather than forgetting a filter. |
| SQLite vectors | The same, as a file per tenant and corpus (`index/vector-engram_memory__<name>.db`, `index/vector-engram_wiki__<name>.db`) when `addons.vector: sqlite`. |
| SQLite graph | A `tenant` and a `slug` column on every table, and in every query. |
| Markdown store | A slug belongs to exactly one tenant. An explicit `--slug` naming another identity's store is refused, not filtered — the store is read straight off disk, where no database filter would help. |
| Vault | Every path is canonicalized and verified to resolve inside the tenant's vault, so a symlink pointing at another vault is refused. Agent writes are confined again, to `agent_subtree`. |
| MCP | `slug` is a tool argument and is validated per call. `tenant` is deliberately **not** a tool argument — it is fixed when the client launches the server, so a model cannot choose its own identity. |

### Migrating existing stores

Moving stores into tenants is not a config-only change: the Qdrant points must be
reindexed into the per-tenant collection (`engram-index`), and the graph re-synced under the
new tenant (`engram-native-graph-sync`). A slug claimed by two tenants fails config
validation, because that is exactly the leak the model exists to prevent.

**Finding stores no tenant owns.** A store under `~/.claude/projects/*/memory` whose slug is in
no tenant's `slugs:` is refused by recall, the indexer and the graph, so on a tenanted install it
is easy to forget. The Atlas **Tenants** page lists them under "Unassigned stores" (slug, memory
count, last modified, newest first), from the read-only `GET /api/atlas/unassigned-stores`
(`stores`, `count`, `memories`, `hint`; `enabled: false` and no stores on an untenanted install,
where the legacy tenant owns every store). Nothing there changes anything: to assign a store, add
its slug to a tenant's `slugs:` and migrate it as above. A symlinked `memory` directory that
points at another store is listed once, under the real directory.

## The wiki corpus (Obsidian vaults)

A tenant's `vault:` points at an Obsidian vault, indexed **read-only** apart from
one agent-writable subtree. It is a separate corpus from memories: its own Qdrant
collection (or SQLite file under `addons.vector: sqlite`), its own payload shape, its own MCP tools.

Separate on purpose. A memory is one atomic fact; a wiki chunk is a fragment of a
long document. Fusing them into one ranking would let a 40-chunk page outvote every
memory in the store — and the prompt hook injects from memory recall on *every*
prompt. Wiki is retrieved when an agent asks for it.

### What gets indexed

Recursive, skipping `.obsidian` (Obsidian's own state), `.trash` (indexing it would
resurrect deleted pages), `.git` and dotfiles. Markdown only.

Chunking is heading-aware: ~400 tokens with ~60 of overlap, splitting long sections
at paragraph boundaries. **Each chunk carries its breadcrumb into the embedding** —
`Runbooks > RabbitMQ > Failover` — because a chunk is retrieved alone and
"restart the broker" is otherwise indistinguishable between four runbooks.

Code fences are respected, so `# comment` inside a shell block is not a heading.
Without that, a page splits at every comment in every snippet and the boundaries
move whenever a sample is edited.

Freshness is per document, keyed on content **plus** the embedding space **plus**
`CHUNKER_VERSION`. Changing chunk parameters therefore invalidates stored chunks
rather than leaving documents looking current.

### The wiki add-on switch

```yaml
addons:
  wiki: auto                     # auto (default) | true | false
```

`addons.wiki` is one install-wide switch, resolved per tenant:

| `addons.wiki` | install with no `tenants:` | tenant with a `vault:` | tenant without one |
|---|---|---|---|
| absent or `auto` | off | **on** | off |
| `true` | off | **on** | off |
| `false` | off | off | off |
| anything else | off | off | off |

- `auto` and `true` serve the same tenants. They differ in one way: `true` on an install where
  no tenant declares a vault is reported as a problem, and `auto` is silent.
- "Has a vault" is a fact about the config: a non-blank `vault:`. An existing but empty vault
  directory is on.
- The words are YAML's boolean words, so an unquoted `yes` or `on` (a boolean to PyYAML, a
  string to the Rust parser) means `true`, and `no` or `off` means `false`. Only `auto`,
  `true`/`True`/`TRUE`, `yes`/`Yes`/`YES`, `on`/`On`/`ON` and the `false`/`no`/`off` spellings
  are modes (the string is trimmed first); `Auto`, `y`, `maybe`, a number, a list or a mapping
  is **not a mode**. It never stops the config loading: the wiki is off everywhere, and the
  value is reported as a problem by `engram-app addons list`, `install.sh`, the daemon's
  health line and Atlas. Off is the safe side, because the wiki writes files.
- There is no per-tenant key, no environment override and no legacy spelling: a tenant is off
  by having no `vault:`. The wiki code is always built, so there is no Cargo feature either.
- An engram 1.9.x ignores `addons.wiki` (it never listed the MCP tools, and its daemon
  indexes any tenant that has a vault).

What the switch controls, each from the same reading of `engram.yaml`:

| where | wiki on for the tenant | wiki off |
|---|---|---|
| MCP server (`engram-mcp`) | lists and serves `wiki_search`, `wiki_fetch`, `wiki_write` | lists exactly the two recall tools; a wiki call is refused (see Tools) |
| Daemon `wiki` task | runs `engram-wiki-index --tenant <name>` once per wiki-on tenant | no child process |
| `engram-wiki-index` | indexes | exits **4** with the reason before any switch, provider or Qdrant check, so `--rebuild` and `--dry-run` cannot create or recreate a collection |
| `install.sh` | installs `engram-wiki-index`; `--silverbullet` provisions the editors | a fresh install does not install `engram-wiki-index`; `--silverbullet` exits 2 |
| Atlas | the tenant row has `wiki: true` and a `wiki_url`; the "Open wiki" link shows | the tenant row has `wiki: false` and `wiki_url: null`; no "Open wiki" link, and its Wiki collection reads "off". Off for every tenant, the Wiki nav item and the wiki suffix in the Tenants heading are hidden as well |
| Codex `AGENTS.md` | the same text on every install (see below) | the same text |

Switching the wiki off **never deletes anything**: not a vault, not an `engram_wiki__<tenant>`
collection, not a running SilverBullet editor, `silverbullet.env`, the Traefik route file, nor an
installed `engram-wiki-index` (an existing copy is refreshed by a later install, never removed).
Recall, the prompt hook and the vector MCP server never read the wiki corpus, so they do not
change either way.

**Daemon.** `task_wiki` follows the switch through `bin/engram_addons.py`, which a shared
fixture (`tests/fixtures/addon_aliases.json`) keeps equal to the Rust reading. It does nothing
and is not listed as failed (a stamped skip, retried at the next 1800 s interval) when the value
is not a mode (one log line with the problem), when the mode is `false` (one log line, only if
a tenant has a vault), when no tenant is on (one log line under `true`, none under `auto`), and
when the vectors are off or the embedding provider is one the Rust indexer cannot serve. It
returns failure (retried at the next tick) when `engram.yaml` does not load, when the wiki is on
and `engram-wiki-index` is not installed (the log says to run `install.sh`; this used to be a
silent skip), when Qdrant is down (only when `addons.vector` is `qdrant`: the embedded store is a file, so there
is nothing to probe), when a child fails, and when a child exits 4: the daemon
only starts tenants it read as on, so a refusal means the two parsers disagree or the config
changed during the pass, and the log line is `wiki: engram-wiki-index refused <tenant>, which
the daemon read as on: <reason>`. The health line carries `wiki` (`mode` and the count of
tenants it is on for) and, when there is one, `wiki_problem`.

**Installer.** `install.sh` asks the `engram-app` it just built (`addons list --json`, the
`config.wiki` block), or `bin/engram_addons.py` when there is no usable build, and has no shell
parser for the value; a fresh install has no config, so the mode is `auto`, no tenant has a
vault and the wiki is off. It reads the switch before it places any file:
`--silverbullet` while the wiki is off exits 2 with "--silverbullet, but the wiki add-on is off
(<reason>). Nothing was installed or changed." and a problem (an unrecognised value, or `true`
with no vault) is a warning. `engram-wiki-index` is installed when the wiki is on for a tenant,
when a copy is already there (refreshed) or when the installer could not read the switch, and
is not installed on a fresh install with the wiki off. The run ends with `wiki: on for N
tenant(s): <names>` or `wiki: off (<reason>)`.

**Atlas.** `GET /api/atlas/tenants` returns, on every shape, an install-wide `wiki` block
(`mode`, `raw`, `effective`, `problem`) and, per tenant, `wiki` (whether the wiki is on for it)
and `wiki_url` (the SilverBullet URL when it is on, else `null`). Atlas shows the mode and
never edits it; the config editors keep `addons.wiki` as written. A helper `engram_addons.py`
that predates the wiki (an Atlas newer than the installed scripts) makes Atlas treat the wiki as
on wherever a tenant has a vault, with `mode` and `raw` null.

**Codex.** The `AGENTS.md` block that `engram_codex.py` writes is a pure function of the
install paths: it says to use `memory_recall` for decisions, preferences, infrastructure and
project facts and, "where the server also lists `wiki_search` and `wiki_fetch`", those for
runbooks and notes. The sentence is the same whether or not a vault exists, so adding or
removing one cannot make `engram_codex.py status` report drift. `wiki_write` is not named.

### Tools

| tool | purpose |
|---|---|
| `wiki_search(q, k)` | matching sections, with breadcrumb, path and score |
| `wiki_fetch(path, heading?, max_chars?)` | whole document or one section, budgeted |
| `wiki_write(path, content, mode?)` | file a note — agent subtree only |

The three tools are listed, and served, only where the wiki is on for the tenant
(see `addons.wiki` above): an install with no vault lists exactly the two recall
tools. The check runs against `engram.yaml` as it is on each call, so `addons.wiki:
false`, a removed `vault:` or a removed tenant stops all three on the next call, with
no restart; a refused call returns a tool error (`wiki_search is not available: ...`)
that says what to change. A vault that moved, or a changed `agent_subtree:`, also stops
them and asks for a new session. `tools/list` is answered from the reloaded config too,
and falls back to what the session started with if the config cannot be read. Clients
usually list tools once, so after a switch-off a running session still shows them and
the call carries the refusal. Only `wiki_write` is not read-only; under Codex's `writes`
approval mode it prompts in an interactive session and is refused under `codex exec`.

`memory_recall`'s own description follows the selected graph add-on, because the two differ in
what a recall does. Under `graphiti` (selected and built in) it reads "Primary memory recall.
Uses the configured graph backend; Graphiti compatibility preserves Graphiti ordering exactly."
(the keyword and vector legs are suppressed there), or "Primary memory recall: keyword index,
vector search and the Graphiti graph, fused." with `recall.graphiti_fuse: true`; with any other
graph it reads "Primary memory recall: keyword index, vector search and the SQLite graph, fused."

`wiki_fetch` is what makes the feature useful: search finds the section, fetch
returns the surrounding document. A truncated fragment is what the memory path
already gives for a long document.

**What the read tools return is redacted.** A vault is hand-written and synced from elsewhere,
so nothing screened it when it was saved. `wiki_search` redacts the title, breadcrumb and text of
every hit it returns (ranking still runs on the raw text, so a credential-shaped word can still
find its page; it is never printed). `wiki_fetch` already printed a redacted document; it now
also matches the `heading` argument against each heading part as written **or** as redacted, so
a heading copied from `wiki_search` or `wiki_fetch` output still resolves, and its "no section
matching" error lists redacted breadcrumbs. This is a behaviour change from 1.x, where the
search result carried the raw text.

**Search quality (2.1).** Two keys shape what `wiki_search` returns; both default to the 2.0
behaviour.

```yaml
recall:
  wiki_max_chunks_per_page: 0    # at most N chunks of one page per answer; 0 = no cap
vector_store:
  recall:
    wiki_threshold:              # min cosine for a wiki chunk; unset = no threshold
```

- `recall.wiki_max_chunks_per_page` stops one long page from filling the whole answer with its
  own sections. The fused ranking (keyword and vector, RRF) is walked in order; a chunk whose
  page already has N chunks in the answer is skipped and the next candidate takes its place, so
  the answer still has `k` hits when the vault holds that many. To make that possible both legs
  look twice as deep (6 x `k` candidates instead of 3 x `k`) while the cap is on. `0` is no
  cap. With the cap, fewer than `k` hits come back only when fewer than `k` chunks survive the
  cap among the candidates.
- `vector_store.recall.wiki_threshold` is sent to Qdrant as `score_threshold` on the wiki chunk
  search, so a chunk scoring under it never reaches the answer. Unset (the default) sends no
  threshold. It is separate from `vector_store.recall.threshold`, which has only ever applied to
  the memory corpus, because wiki chunks and memories score on different scales. A set value
  is honoured as written (`0` included); it applies to the vector leg only, so the keyword leg
  still answers when nothing clears it. Measure before setting one, as for `threshold`.

### Agent writes

Only under `<vault>/<agent_subtree>` (default `_agent/`). Four independent guards, then one more check on the path itself:

1. **Containment** — must resolve inside the vault, symlinks and `..` included.
2. **Subtree** — and inside the agent subtree, so curated pages cannot be touched.
   Separate from (1) deliberately: a change to one must not widen the other.
3. **Markdown only** — a sync client propagates whatever is in the vault.
4. **Redaction before the write**, not merely before indexing. A credential in a
   synced vault has left the box whatever the index holds.

A fifth, narrower check sits in front of the four: a **path that looks like a credential is
refused** (`the path looks like it contains a secret; choose a path without credentials or long
token-like strings`), without echoing it, because a file name is not content and the redaction
above does not cover it. Each path segment is tested on its own, and an `sk-` hit counts only at the start of a segment or
after a non-alphanumeric character (so `task-management-and-planning.md` is not read as a key);
an ordinary long nested path is not mistaken for a token. It runs after the `.md` extension check.

Writes are temp-file + fsync + rename, so Obsidian never renders a half-written
page. `mode` is `create` (default, refuses to overwrite), `append`, or `replace`.

### Getting content in

engram only reads. Point the vault directory at Obsidian Sync, Syncthing, git or a
mount — indexing is sha-based, so a file that appears later is picked up on the
next pass with no further configuration. No locking against Obsidian's own file
watcher is needed while agent writes stay inside `_agent/`, which the human does
not edit; that guarantee does **not** extend to widening the subtree.

## Backups (encrypted, off-host)

A daily [restic](https://restic.net) backup of the **authoritative** data — the
`.md` memory stores and the Obsidian vaults, plus `engram.yaml`
so a restore stands the system back up. The vector index (Qdrant, or the `vector-*.db` files)
and the SQLite graph are **not** backed up: they are rebuildable from the `.md` store (`--rebuild`, and a graph sync that
re-runs the LLM per memory), so backing them up would be redundant weight.

Off by default. The daemon's `backup` task no-ops until you enable it and supply
credentials; `./install.sh --backup` provisions everything.

### Why restic

Client-side AES-256 encryption, always on — the data carries infrastructure
detail and the restore set includes `graph/.env`, so the store (Backblaze B2 or
any S3-compatible bucket) must never see plaintext. Also: content-addressed
dedup (a daily snapshot of an unchanged 4 MB set is nearly free), snapshot
history, retention (`forget --prune`), and integrity checking.

### Configuration

The non-secret knobs live under `backup:` in `engram.yaml` (see
`engram.yaml.example`). The **secrets never go in `engram.yaml`** — they live in
`~/.config/engram/daemon.env` (mode 600), beside the Telegram
token:

| env var | meaning |
|---|---|
| `ENGRAM_BACKUP_PASSWORD` | restic encryption password |
| `ENGRAM_BACKUP_S3_KEY_ID` | B2/S3 application key id |
| `ENGRAM_BACKUP_S3_KEY` | B2/S3 application key |
| `ENGRAM_BACKUP_REPO` | optional: an explicit restic repo string, overriding the endpoint/bucket composed from the config |

> **Lose the password and the backups are unrecoverable.** That is what
> client-side encryption buys you, and it is not reversible. Store it in a
> password manager the moment the installer prints it.

### Operating it

`bin/engram_backup.py` is operator-runnable as well as daemon-called:

```
engram_backup.py status      # configured? reachable? latest snapshot?
engram_backup.py init        # create the repository (idempotent)
engram_backup.py backup      # snapshot + prune
engram_backup.py snapshots   # list, newest first
engram_backup.py check       # verify repository integrity
engram_backup.py restore --snapshot latest --target DIR
```

**Restore never touches live data.** It stages into a directory (default
`~/.claude/restore-<timestamp>/`) for you to review and move into place
yourself — restoring memories in place would be destructive.

### What it backs up

`~/.claude/projects/*/memory/` (the `.md` stores), each tenant's `vault:` (minus
`.obsidian/` and `.trash/`), `engram.yaml`, and `graph/.env`. Transcripts
(`*.jsonl`) and the rebuildable indexes are excluded.


## Store sync (the `sync/git` add-on)

An off-box, **versioned** copy of the memory stores in a git remote you own (a private repo on any
git host, or a bare repo on another machine), with a safe restore. Off by default; nothing here runs
until `addons.sync: git` and `sync.remote` are set. It is the cheap, readable counterpart of the
encrypted restic backup above: every sync is a commit, so `git log -p` is the history of every
memory, and a restore takes one store (or one older version of it) back without restic.

```yaml
addons:
  sync: git                    # none (default) | git
sync:
  remote: git@github.com:me/engram-memory.git   # required; an ssh URL, https URL, or a path
  branch: main                 # default main
  interval_seconds: 79200      # default 79200 (22 h): the daemon's "daily"
  include_staging: false       # default false: copy .staging/ candidates too
  tenants: [alpha, beta]       # default: every tenant
  author: { name: engram sync, email: engram-sync@localhost }   # the commit identity
```

| key | default | meaning |
|---|---|---|
| `addons.sync` | `none` | `none` or `git`. Anything else loads with sync off and a reported problem. |
| `sync.remote` | none, **required** | The git remote. An ssh URL (`git@host:me/r.git`, `ssh://...`), `https://host/...`, `git://`, `file://` or a plain path. A remote that embeds credentials (`https://user:token@host/`, `ssh://user:pw@host/`), starts with `-`, or uses a remote helper (`ext::...`) is refused. |
| `sync.branch` | `main` | The branch pushed. |
| `sync.interval_seconds` | `79200` | Minimum seconds between daemon runs. The daemon only looks at a task when its timer ticks (the shipped systemd timer, `engram.timer`, fires once a day at 05:00; the container loop every 60 s), so this is a floor, not a schedule. `daemon.intervals.sync` overrides it. |
| `sync.include_staging` | `false` | Also copy each store's `.staging/` (quarantined harvest candidates). Turning it off again removes them from the tip; history keeps them. |
| `sync.tenants` | all | Which tenants to copy. Names must exist under `tenants:`. |
| `sync.author` | `engram sync <engram-sync@localhost>` | `name` and `email` of the commits (author and committer). |

**Set-up with an ssh remote.** Create an empty private repo, then give this box a key that can push
to it and nothing else (a deploy key with write access on GitHub, or a dedicated user on your own
server). The daemon has no terminal, so the key must work without a prompt: an unencrypted key, or
an agent. Test it as the daemon's user, then turn it on:

```
git ls-remote git@github.com:me/engram-memory.git     # must answer without asking anything
# engram.yaml: addons.sync: git and the sync: block above
engram_sync.py push        # the first run; the daemon repeats it daily
engram_sync.py status
```

git never prompts (`GIT_TERMINAL_PROMPT=0`, no controlling terminal) and uses your ssh config and
credential helpers as they are. **No credentials are ever stored in `engram.yaml`**, and any URL
shown in output, logs or errors has its userinfo replaced by `***`.

### What is synced

The working repo is `~/.claude/sync/repo` (`ENGRAM_SYNC_DIR` moves `sync/`), laid out as
`<tenant>/<slug>/<file>.md` (`_untenanted/<slug>/` on an install without tenants), plus a
`.engram-sync.json` marker. Per store only regular `.md` files are copied, up to 1 MiB each; hidden
directories (`.quarantine`, `.trash`, `.approvals`, `.expired`), symlinks and other file types never
are. A store that no tenant claims is not copied (the daemon's rule everywhere). One commit per run
that changed something, `sync: +added ~changed -deleted across N store(s)`; an unchanged run makes no
commit and pushes nothing.

**Not synced, on purpose:** the graph databases (SQLite, Neo4j, Graphiti) and the vector indexes
(Qdrant) are derived from the stores and rebuilt by the daemon's `graph` and `vector` tasks (or a
re-index) after a restore; Obsidian vaults, `engram.yaml` and credentials. For those, and for an
encrypted copy, use "Backups". The graphiti add-on's opt-in `export/<tenant>/` (a local, derived copy
of one tenant's graph group, `daemon.graphiti_export`) is unrelated: it never leaves the box and sync
does not read it.

### The secret gate

Every file is scanned with `engram_secrets` **before** it is written to the working repo, with the
gate `memory_stage_apply` applies to what enters a store (every `SECRET_RE` match is a finding,
except public values such as EVM and chain addresses and `originSessionId` metadata; recognised
credentials always are). The file **name** is scanned too. A file with a finding is **refused**: not
copied, not committed. The run still pushes everything else and exits `4`; the daemon logs it and
stamps the run. Refusals are reported as `path (line N)`, in the output, in `status` and in
`~/.claude/sync/state.json`, **never the value** (a file name that is itself the secret is masked).
A file that was clean when it was synced and later gains a secret keeps its last committed version in
the repo; fix the file and the next run syncs it. If the scanner cannot be loaded nothing is synced.

**Last line of defence.** Just before every commit the staged blobs themselves (the index, not the
working tree) are scanned with the same gate. A flagged file is unstaged and put back to its last
committed version (removed if it never had one), the rest is committed, and the run exits `4`; if the
index still holds a secret after that, the run aborts with nothing committed. This is also why a
refused file's copy in the working repo is reset to the committed version instead of left modified.

**Source stores are read without following links.** Each live store is opened below the engram dir
with `O_NOFOLLOW` at `projects/`, the slug and `memory`, and read through directory descriptors;
symlinked files and sub-directories inside a store are skipped, never followed. A store that is
reached through a symlink is read only when it is an alias of **another store of the same selected
tenant** (then it is skipped and the canonical store is synced once, under its own name). A link to
anywhere else, another tenant's store included, is refused: reported as `REFUSED store <tenant>/<slug>`,
never read, exit `4`, and its copy in the repo is left alone. Tenant selection therefore cannot be
bypassed with a link.

### The remote moved

History is never rewritten and there is no force push. Before touching anything a run asks the remote
for the branch tip and fetches it. If the remote has commits the working repo lacks (another box, a
web edit) the run **stops with exit 3 before it mirrors or commits anything**, so nothing is lost
and nothing is half done, and says how to look (`git -C ~/.claude/sync/repo log --oneline
HEAD..origin/main`). The daemon reports the task as failed until you act. To continue over a remote
that is strictly ahead, run `engram_sync.py push --fast-forward` (moves the working repo to the
remote tip, then adds the new commit on top; the stores are the source of truth for the paths they
own). A **diverged** history is never merged automatically: reconcile it in the working repo by hand.
A fresh box (no working repo yet) adopts the remote history instead of diverging from it. An
unreachable remote exits 1 after committing locally; the next run pushes both. A store directory that
is missing, or that has no files while the repo holds some, is left alone (`--allow-empty-store`
lets an empty store delete its copy).

### The remote is not trusted

The working repo holds whatever the remote holds. A fetched tree that contains a symlink or a
submodule is **refused before it is checked out** (exit 1, nothing mirrored, nothing pushed), git runs
with `core.symlinks=false`, and every read and write in the working repo and in a restore destination
uses no-follow directory descriptors with exclusively created temp files: a symlink in any tenant,
store or sub-directory component, or a plain file replaced by a link, is refused instead of followed.
`restore --apply` checks every component of every destination (the `projects/<slug>/memory` path
below the engram dir, sub-directories, files) before it takes the backup or writes the first file; a
store you keep behind a symlink is therefore refused, so restore with `--to` and move the files.

### Operating it

```
engram_sync.py push [--fast-forward] [--allow-empty-store] [--json]
engram_sync.py status [--json]      # last push, pending changes, remote reachable? (pushes nothing)
engram_sync.py restore --tenant T --slug S [--at COMMIT] [--to DIR | --apply [--force]] [--dry-run]
```

Exit codes: `0` done, `1` failed (unreachable remote, git error), `2` bad config or usage, `3` the
remote moved or diverged, `4` pushed, but the secret scanner refused files.

**Restore** never writes by accident. With neither `--to` nor `--apply` it is a dry run that lists the
files. `--to DIR` writes the store's files into an **empty or new** directory (refused otherwise, and
for a symlink), so you can diff and move them yourself. `--apply` writes into the live store path of a
configured store: it refuses a non-empty store; `--force` first takes a backup with
`engram_backup.py backup` (so restic must be set up, with its environment present) and stops, changing
nothing, if that backup fails. Files are replaced one by one, atomically; files that are not in the
snapshot are never deleted. `--at` takes a commit, branch or tag (default: the newest known). A box with no
working repo fetches it from the remote first. After a restore the graph and vector indexes catch up
on their own, or re-index at once. Store slugs begin with a dash (`-root-proj`): `--slug -root-proj` works.

**Python and git.** `engram_sync.py` needs Python 3.9 or newer, PyYAML (to read `engram.yaml`, like
`engram_backup.py`) and a `git` on the PATH; nothing else. It runs git with explicit `-C`, no shell, no
hooks, no user attributes or excludes, and only the file, git, ssh, http and https transports.

## SilverBullet (browser editor over the vaults)

The vaults are server-side markdown; [SilverBullet](https://silverbullet.md) lets
you edit them from any browser on the tailnet without a sync layer, because it is
server-first — it serves the directory directly. engram keeps indexing the same
files; SilverBullet is just the human's editor. `./install.sh --silverbullet`
stands it up; `silverbullet/README.md` is the full guide.

The editors belong to the wiki add-on: `--silverbullet` needs the wiki **on** (a tenant with a
`vault:` and `addons.wiki` at `auto` or `true`). While it is off the installer exits 2 before it
places a file, and says why and what to change. That is a behaviour change: on an install with
no vault `--silverbullet` used to warn and carry on. Turning the wiki off later does not stop
or remove a running editor, `silverbullet.env` or the Traefik route (see "The wiki add-on
switch").

- **One instance per tenant**, each mounting only its own vault AND on its own
  Docker network — so a compromised or mistaken editor can reach neither another
  identity's files nor another instance over the network. (Each still has
  ordinary outbound internet egress, which SilverBullet's Library sync needs.)
- **Tailnet-only.** Instances bind `127.0.0.1:3011..3014`; the Traefik gateway
  gives each a `wiki-<tenant>.home.arpa` hostname with TLS. No public exposure,
  no Tailscale funnel.
- **Reachable from atlas.** The atlas dashboard's **Wiki** nav item opens the
  SilverBullet vault of the currently selected tenant in a new tab, and the
  **Tenants** tab lists each tenant's vault with an "Open wiki" link. atlas builds
  `https://wiki-<tenant>.<suffix>` where `<suffix>` is `ui.wiki_host_suffix` in
  `engram.yaml` (default `home.arpa`) — set it to match the `SB_HOST_SUFFIX` used
  at install. It is a link to a separate origin with its own `SB_USER` login, not
  an embed, so the two keep independent sessions.
- **Work vaults read-only by default** (`SB_READ_ONLY`) — an EDITOR-layer control:
  it stops edits through the SilverBullet UI, but root inside the container can
  still write the bind-mounted vault. It is a posture, not a filesystem lock; a
  hard guarantee would need a kernel read-only mount with a separate writable
  path for SilverBullet's auth state, which this setup does not do. Remove the
  flag in `silverbullet/docker-compose.yml` to make a tenant read-write.
- **Auth** is SilverBullet's own `SB_USER` (with lockout), stored per tenant in
  `~/.config/engram/silverbullet.env` (mode 600). Traefik adds TLS, not a second
  password; a commented basicAuth middleware is available for defense-in-depth.
- The only file SilverBullet writes into a space is `.silverbullet.auth.json` — a
  dotfile the wiki walker ignores and the backup excludes, so nothing leaks into
  recall or needs configuring.

**Known interactions, stated plainly:**
- The image is pinned by digest (`:v2@sha256:…`); re-verify SilverBullet's
  on-disk footprint when you bump it, since the "only a dotfile" property was
  established empirically against that digest.
- `SB_USER` is passed as a container environment variable, so it is visible to
  anyone with Docker API/root access (`docker inspect`). That is inherent to
  SilverBullet's auth; the 0600 env file only protects it at rest from ordinary
  users.
- If you use SilverBullet's **Library** (downloaded templates/plugs land as `.md`
  under `Library/`) or let it create a space `CONFIG.md`, those are ordinary
  markdown and engram WILL index them. If that pollutes recall, exclude them with
  SilverBullet's `SB_SPACE_IGNORE` or keep them out of the vault root.
- The vault is bind-mounted `:z` (shared SELinux label) because BOTH the
  container and the host-side engram daemon/backup touch it; a private `:Z` label
  would lock the host processes out. On an Enforcing host, confirm the daemon can
  still read the vault after the first `up`.

## Web authentication (atlas + SilverBullet)

engram's own binaries have **no auth and need none** — the API (`127.0.0.1:8787`),
the CLI, the MCP server and the daemon are loopback/local and trusted. The thing
that needs protecting is the **web surface**: the atlas dashboard is published at
`engram.home.arpa` through the Traefik gateway, and its config editor can rewrite
`engram.yaml`, so over the LAN it must require a login. `./install.sh --web-auth`
provisions one.

**One credential, two enforcement points, web-only:**

- **atlas** → a Traefik `engram-auth` basicAuth middleware (bcrypt htpasswd,
  the same scheme the gateway's other routers use), attached to the existing
  `engram` router. This is the auth engram itself lacked.
- **SilverBullet** → each instance's `SB_USER` is set to the *same*
  `user:password`, so one credential logs into both. SilverBullet is not double-
  fronted by the gateway middleware, so there is no second prompt.
- **Web only** — all of this is at the gateway and the web apps. The loopback
  API, CLI, MCP and daemon never cross it and stay unauthenticated by design.

This is **shared credentials, not single sign-on**: the same user:password is
enforced separately by Traefik (atlas) and SilverBullet (its own `SB_USER`), with
no shared session — logging out of one does not affect the other. Traefik
basicAuth has no lockout; SilverBullet's own login does. Rotate by re-running
`--web-auth`, which also force-recreates any running SilverBullet instances so
the new login takes effect.

The credential is provided once (or generated) and stored in
`~/.config/engram/silverbullet.env` (mode 600) as `ENGRAM_WEB_USER` /
`ENGRAM_WEB_PASSWORD`, plus the `SB_USER_*` lines SilverBullet reads. It is never
printed to the installer output. Note that, as with any basicAuth, `SB_USER` is
visible to anyone with Docker/root access (`docker inspect`); the file mode
protects it at rest from ordinary local users.

Re-run `--web-auth` to rotate: it overwrites the htpasswd and the `SB_USER_*`
lines in place (and backs up the gateway's `tls.yml` before touching the router).
