# engram architecture

engram has two layers: a **Markdown store** (the source of truth) and a **knowledge
graph** (a synced associative index over it). Everything else — harvest, consolidation,
fixation, recall — is a pipeline modeled on human memory, with all LLM work behind one
pluggable backend.

## 1. The store (source of truth)
- Memories are `.md` files in `~/.claude/projects/<slug>/memory/`. One file = one fact.
- Frontmatter `name` / `description` / `type` (`user` | `feedback` | `project` | `reference`),
  then a body in the **Summary → numbered Index → Body** shape so a file is graspable at a glance.
- `MEMORY.md` is the index (one line per memory) loaded into context each session.
- `[[wiki-links]]` cross-link memories (and become graph edges).
- `save_memory.sh` / `delete_memory.sh` are the only writers; they hold an flock on the
  index and (if `CLAUDE_MEMORY_REPO` is set) mirror to GitHub with sha-conflict retries.

## 2. The pipeline (the memory life-cycle)
```
encode            consolidate            fixate                 recall
transcript ─▶ .staging ─▶ .md store ─▶ (curate/fixate/distill) ─▶ graph ─▶ Claude
 harvest      graduate     (trusted)      light pass + scoring     insert    (MCP)
```
- **Encode — `memory_harvest.py`**: pulls durable candidate facts from the session
  transcript into `.staging/` (quarantined), with provenance (user-direct vs assistant).
- **Graduate — `memory_stage_apply.py`**: gated promotion of clean candidates into recall
  (confidence threshold, dedup, injection check). Ships in dry-run.
- **Consolidate — `/memory-curate`**: clusters narrow siblings into class-level umbrella
  memories (systems consolidation). Human-gated.
- **Fixate — `/memory-fixate` + `memory_score.py`**: deterministic scoring (age, recall
  frequency, distillation-survival, injection-suspicion) graduates a memory
  *suspect → provisional → corroborated → fixed*, and grows its review interval as it stabilizes.
- **Distill — `memory_distill*.py`**: compress a cluster's prose while *mechanically*
  guaranteeing hard-fact coverage (ports/paths/ids preserved verbatim).
- **Promote — `memory_skill_autoinstall.py` / `/memory-to-skill`**: a fixated, procedure-
  rich, user-direct memory can graduate into an installed Claude Code skill (5 safety gates).

## Agents

The core is agent-agnostic; an agent is an adapter on three seams:

1. **Recall tools** — the `engram-mcp` stdio server (`memory_recall`, `memory_recall_hybrid`),
   registered with each agent's own MCP mechanism.
2. **Prompt-time recall** — `engram-recall-hook` takes `{prompt, session_id, cwd}` on stdin and prints
   a `<relevant-memory>` block. Claude Code runs it as a `UserPromptSubmit` hook; opencode through
   `integrations/opencode/engram-recall.ts`; Hermes through a `pre_llm_call` shell hook
   (`integrations/hermes/engram-recall-hook.py`), whose `{"context": ...}` Hermes appends to the user
   message. Each agent also gets standing instructions on when to recall and how to save
   (`SOUL.md` for Hermes, `AGENTS.md` for opencode).
3. **Encode** — harvest reads Claude-shaped JSONL transcripts. `bin/engram_sources.py` converts opencode
   (`opencode.db`) and Hermes (`state.db`) sessions into that shape under `<store>/.sources/`, keeping only
   user and assistant text. The harvester's injection stripping and provenance rules then apply unchanged.

Two lenses run over the store: **curation** (structure/dedup) and **fixation**
(trust/security). The light pass runs both cheaply; neither mutates destructively.

## 3. The backend abstraction — `engram_llm.py`
Every LLM/embedding call routes through one module so the same engine runs on any hardware:
- `generate(prompt, role)` → **ollama** (model picked by `tier` preset over the MoE roles)
  or **claude** (`claude -p`, headless).
- `embed(text)` → Ollama `nomic-embed-text` when reachable, else CPU `fastembed`
  (`nomic-embed-text-v1.5`). **Both 768-dim**, so the graph's vectors are stable across
  backends and never need a paid API.
- `memory_ai.py` holds config (`engram.yaml`) and delegates `ollama_generate`/`ollama_embed`
  to `engram_llm`, so existing callers route through it unchanged.

## 4. The graph (associative + temporal index)
- **SQLite**, one local file: `~/.claude/index/graph.db` (`addons.graph: sqlite`, the default and
  the only graph add-on built in by default; `graphiti` is an opt-in Cargo feature, see 4a). Memories, their extracted facts (each with an embedding) and typed triples
  (`subject relation object`, with confidence, tense and status), scoped by tenant and slug.
- `engram-native-graph-sync` (Rust) is the writer: new or edited `.md` → LLM extraction
  (facts + triples) → embeddings → SQLite, one memory at a time, with a commit marker written
  last so an interrupted sync is retried. A `supersedes` triple retires the older claim it
  replaces, ordered by the source file's mtime (file name breaks ties).
- Authority model: **.md-authoritative**; the graph is an index. It is rebuildable, but a
  rebuild re-runs the LLM over every memory, which is why it is a file worth keeping.
- **How Claude consumes it**: the prompt hook (`engram-recall-hook`) and the `engram-rust` MCP
  server (`memory_recall`) read it for facts about the prompt's entities; the `.md` store stays
  directly readable for verbatim facts.
- An older install that still has the Neo4j graph copies it once with `engram-graph-to-sqlite`.
  A Graphiti graph is not copied: it stays in Neo4j and is served by the graphiti add-on (4a).

## 4a. Add-ons and the graph seam
An **add-on** is an optional piece of a build, named in one const registry
(`crates/engram-addons`, a leaf crate with no engram dependencies). A row says what it is
(`kind`: `graph`, `embed`, `wiki` or `rerank`), its canonical config name and legacy aliases, which Cargo
`feature` builds it, whether it is `compiled` in this binary, the `capabilities` it offers
(`scope:slug`, `scope:tenant`, `fact_lookup`, `file_recall`, `native_write`, `writer_status`,
`stats`, `neighbors`, `evidence`, and for graphiti `fact_search`, `entity_resolution`, `multi_hop`,
`temporal`; for the wiki add-on `wiki_search`, `wiki_fetch`, `wiki_write`; for the rerank add-on `rerank`, `score_threshold`), its `services` and `install_deps`, and the `contract_version` of its
out-of-process JSON contract (0 = none).
Rows are always present, so an add-on that is not built in can still be listed and named in a
hint. Two kinds of field depend on the build differently: `feature`, `services` and
`install_deps` say how to get an add-on whose code is in the tree and are listed in every
build; `capabilities` say what this binary serves and are empty while `compiled` is false, so
`GraphAddon::supports` stays truthful. A row with no `feature` that is not compiled would
have none of them (no row is like that today). The table is a `const`, not a plugin loader: a new
add-on is a new row plus its code in the same PR, and the registry is closed at build time.

| kind | name | alias | built in |
|---|---|---|---|
| graph | `sqlite` | | always (the default) |
| graph | `neo4j` | `native` | with the `neo4j` feature (off by default) |
| graph | `graphiti` | `graphiti_compat` | with the `graphiti` feature (off by default) |
| embed | `onnx` | | with the `embed-onnx` feature (on by default in `engram-app`) |
| embed | `llama_cpp`, `ollama`, `fastembed` | `openai` (of `llama_cpp`) | always (descriptors only; one per `embed.provider`) |
| wiki | `vault` | | always (`addons.wiki` switches it) |
| vector | `qdrant` | | always (the default) |
| vector | `sqlite` | | always (`addons.vector` selects it; appended in 2.1) |
| llm | `ollama`, `llama_cpp`, `claude`, `ccg` | | always (descriptors only) |
| agent | `claude_code`, `codex`, `hermes`, `opencode` | | always (descriptors only) |

`llm` and `agent` are descriptors only: no trait, no Cargo feature, no capabilities, until a
kind has a second implementation to dispatch between. `vector` got its second implementation in
2.1 and with it a seam (section 4b): `addons.vector` picks `qdrant` (the default) or `sqlite`, both
always built, neither with a capability. `addons list` marks an llm row selected when `backend:`
names it, a vector row when it is the one `addons.vector` names and `vector_store.enabled` is
true, and an embed provider row when `Config::embed_provider()` names it (`onnx` has no key);
agent rows have no selection (`null`) but carry `connected` / `wiring`, a read-only look at each
client's config files (`crates/engram-app/src/connected.rs`, CONFIG.md).

- **Selection** is `ENGRAM_GRAPH_BACKEND` > `addons.graph` > `graph.backend` > `sqlite`,
  resolved by `Config::graph_selection` (never fails: an unknown name comes back as data).
  Python reads the same rule through `bin/engram_addons.py`; a shared fixture
  (`tests/fixtures/addon_aliases.json`; `embed_providers.json` for the embed rows) keeps the two copies equal. See CONFIG.md.
- **The graph seam** is three traits in `engram-graph` (`GraphRead`, `GraphWrite`,
  `WriterStatus`) that `SqliteGraph` and `Neo4jGraph` implement. Callers hold a `GraphClient`, a facade over
  a private enum, and get one with `GraphClient::connect(&config, config_path)`, the single
  place the selection is turned into a backend (`connect_selected(&selection, config,
  config_path)` is the same step for a caller that resolved the selection itself). A phase that
  adds an add-on adds an enum arm and flips `is_compiled`; no caller changes. For sqlite the facade serves exactly what it served
  before (fact lookup, keyword and semantic file recall, the sync protocol). `stats`, `neighbors`,
  `synced_files`, `pending_count` and `evidence` are in the trait contract and the capability list and
  are facade methods for every add-on; their caller is `engram-graph-query` (4a-ter).
- **Native backends rank in one place.** `sqlite` and `neo4j` hold the same model
  (`EngramMemory` / `EngramFact` / `EngramTriple`, scoped by tenant and slug; on Neo4j the
  labels and properties 1.4 wrote, so its graphs read and `engram-graph-to-sqlite` still copies
  them). Each backend only fetches candidate rows for one scope (SQLite: `instr` prefilters;
  Neo4j: `toLower(..) CONTAINS` through the memory, so 1.4's orphans are never read); the
  whole-word rule, scores, per-token caps, tie-breaks and limits are applied by
  `engram-graph/src/rank.rs` for both. The conformance suite (`tests/conformance.rs`) runs one
  set of scenarios on each backend, plus a differential test that writes one generated store
  to both and compares every read; its Neo4j leg needs a server (`neo4j-live.yml`, never the
  loopback ports 7474/7687). A Neo4j write is one transaction per call (several statements
  in one request to the transaction endpoint), as each SQLite write is one transaction.
  Neighbours are returned in write order on both: SQLite by row id, Neo4j by a `seq` set at
  creation (milliseconds times 1000 plus the position in the write).
- **Copying between add-ons** is `engram-graph-copy` over `engram_graph::copy`: a store is read
  into plain rows (`CopySet`: `SqliteGraph::export` on a read-only file, `copy::read_neo4j`, or
  `copy::read_graphiti`, which is store-driven and keeps only files whose current bytes an
  episode ingested), written with `SqliteGraph::import` or `Neo4jGraph::import` (each replaces
  the scope atomically), read back, and accepted only when both manifests (counts plus a SHA-256
  of every row, sorted) are equal. No reader has a write statement (a test checks it).
- **Loads, refuses with a hint.** A selected add-on that is unknown or not built in does not
  make the config unloadable. `connect` returns `GraphError::AddonUnavailable` carrying an
  operator hint; the graph leg of recall puts it in its leg status and the other legs still
  answer; the sync exits non-zero; the daemon's graph job logs it and skips. The hint is
  source-aware (CONFIG.md "An add-on that is not built in"): a Graphiti graph is never
  pointed at `engram-graph-to-sqlite`, which copies only native `Engram*` graphs.
- **Capability gates run before `connect`.** A caller that needs a capability the selected add-on
  lacks says so without opening a transport or reading a password: `engram-native-graph-sync`
  refuses a graphiti selection (`native_write_refusal`) once the add-on is compiled, and an
  unbuilt selection still reaches `connect` to get its not-built hint.
- **`engram-app addons list [--json]`** prints the registry, the build's `compiled` flags and
  the graph selection and the wiki mode with its per-tenant state, and works with no config and
  no API token.
- **Embed.** `engram-embed` is the `onnx` embed add-on, built behind the `embed-onnx` feature
  (default on in `engram-app`; `install.sh` turns it off unless asked, because the prebuilt
  onnxruntime needs a newer glibc than EL9 has). Nothing selects it from `engram.yaml`.

### 4a-bis. The graphiti add-on (Cargo feature `graphiti`)
Graphiti is the Neo4j knowledge graph the 1.x line wrote from Python. It comes back as an
add-on, not as a default: the feature (`engram-app/graphiti`, forwarded through
`engram-graph`, `engram-hybrid` and `engram-addons`) adds code and no dependency, and
const assertions in `engram-graph` and `engram-hybrid` make a partly forwarded feature fail to
compile, so the registry's `is_compiled` and the code can never disagree. The split is the
add-on's own: Rust reads, Python writes.

```
 .md store ──daemon graph task──▶ graph/graph_sync.py --insert ─▶ memory_graph_insert.py ──▶ Neo4j
                                   (add-on venv, per tenant+store)     (Graphiti, Bolt 7687)    ▲  ▲
 prompt hook ── fast: one Cypher read, Rust, HTTP 7474 (engram-graph/src/graphiti.rs) ───────────┘  │
 memory_recall ─ full: graph/memory_graph_recall.py --json-full, in the venv (engram-hybrid) ───────┘
 engram-graph MCP ── graph/mg_mcp_server.py: memory_search_facts / memory_neighbors / memory_stats
```

- **Read side (Rust, `engram-graph/src/graphiti.rs`).** `GraphitiGraph` implements `GraphRead`
  (facts for tokens, stats, neighbours) and `WriterStatus` (the writer's `insert_state.json` and
  `sync_state.json` per store) over `CypherHttp`, the one Cypher-over-HTTP transport that the
  Neo4j copy tool shares. File recall and the eight write methods answer `Unsupported`. Every
  statement is partitioned by `group_id` = the tenant and drops edges with `invalid_at` or
  `expired_at`; none takes a slug, because Graphiti's `Entity` nodes have none.
- **Recall mode (`engram-hybrid/src/graphiti.rs`).** Full recall with graphiti selected and built
  disables the keyword and vector legs, takes Graphiti's own order from the Python child (no RRF) and
  fails closed if the child fails. The child runs in the add-on venv (`ENGRAM_GRAPH_PYTHON`, no
  `python3` fallback), under the recall deadline, and its reply must carry `contract: 1`
  (`check_contract`), so scripts and binary that disagree are refused instead of half parsed. With
  `recall.graphiti_fuse` the child's order is instead one RRF voter beside the keyword and vector legs,
  and a failed child degrades to them (reported in `legs.graph`). The fast
  path is the native read, behind a tenant-scope guard (untenanted, only the pinned store is served).
  A `RecallEnv` carries everything the mode reads from the process (selection, pinned store, paths) so
  tests drive it without touching the environment.
- **Writer and tools (Python, `graph/`).** Restored from the deployed line with small adaptations:
  pinned `requirements.txt`, an interpreter that is the venv's or nothing, the `contract` echo,
  and an MCP server that resolves its tenant from the session's store when `ENGRAM_TENANT` is unset.
  The scripts live in `~/.claude/graph/` beside their own venv, `.env`, `state/` and the Neo4j data
  directory; core engram never imports them and the installer never recreates or deletes any of it.
- **Daemon.** `task_graph` dispatches on the selection: graphiti runs the writer per tenant and store
  and refreshes edited memories; sqlite runs `engram-native-graph-sync`. `export` (opt-in: only with
  `daemon.graphiti_export: true`; writes the group's memories verbatim into
  `~/.claude/graph/export/<tenant>/`, a git repo with one commit per changing run, then reports
  byte-exact round-trip drift against all of the tenant's stores) and `reconcile` (superseded-fact report) exist only under graphiti and are a
  permanent skip otherwise. Missing footprint or Neo4j down defers the task; it never falls back to
  another writer. `health` reports Neo4j.
- **Authority and limits.** The `.md` store stays authoritative; the Graphiti graph is a rebuildable
  index like the others. Two properties are inherited, not fixed: entities merge per store, so one
  group can hold same-named nodes and reads return their union; and the writer never sets
  `invalid_at`, so supersession is not detected (reads honour it when Graphiti sets it). Atlas, the
  one-store API and the TUI reach the graph through `engram-graph-query` (4a-ter), so their graph
  views work on a graphiti box.
- **Install.** `install.sh` asks the built `engram-app` which feature the selected row names and
  rebuilds with it, places the scripts before the binaries (new scripts work with old binaries, not the
  reverse), and builds the venv with `uv` without ever recreating an existing one. See CONFIG.md
  "The graphiti add-on".

## 4a-ter. The Python seam: `engram-graph-query`
Atlas, the one-store API (`bin/engram_api.py`) and the TUI used to open `graph.db` themselves,
each with its own SQL, none of it filtered by tenant, and all of it empty on a graphiti box. They
no longer open any graph. They run one Rust binary, `engram-graph-query`, through one stdlib
helper, `bin/engram_graph_query.py`, so the scoped reads have a single implementation.

```
 Atlas (atlas_api.py) ─┐                                        ┌─ sqlite   ─ graph.db (scope: tenant+slug)
 engram_api.py        ─┼─ engram_graph_query.py ── spawn ──▶ engram-graph-query ─┤
 engram-tui.py        ─┘   (stdlib, py3.9)        one JSON doc   (GraphClient)    └─ graphiti ─ Cypher over HTTP (scope: group = tenant)
```

- **The binary** (`crates/engram-app/src/bin/engram-graph-query.rs`, shipped by every build, no
  Cargo feature of its own) has four verbs: `stats`, `neighbors --entity`, `synced-files` and
  `evidence`. The caller names the stores with a repeatable `--slug=<s>`; the binary never derives
  a store or a tenant from the cwd, `HOME`, the pin or the environment. Each slug resolves to the
  tenant that owns it (`engram_tenant::resolve_tenant`, then `Tenant::graph_scope`), so one call
  can span tenants. `--tenant` is only a cross-check (a slug owned by another tenant is a
  `foreign_slug` row) and, unlike the other binaries, has **no** `ENGRAM_TENANT` binding. On an
  untenanted install the legacy tenant owns every slug. It connects with
  `GraphClient::connect_selected`, checks the capability the verb needs once before any row
  (`stats`, `neighbors`, `writer_status`, `evidence`), and spends one `--timeout-ms` budget (default
  10 000) over the whole call: each backend call runs under `tokio::time::timeout`, and a row not
  reached comes back as `timeout`. A synchronous SQLite call cannot be interrupted by the budget;
  the 5 s busy timeout and the helper's subprocess timeout bound it.
- **A missing SQLite graph answers empty.** On a sqlite selection whose `graph.db` does not exist
  the binary does not connect: every owned row answers zeros or empty lists, exit 0, and nothing
  is created (a sqlite box before its first sync). An existing file is opened the way recall opens it.
- **The document** is one JSON object on stdout: `contract` (`GRAPH_CONTRACT_VERSION`, 1; additive
  keys do not bump it), `tool`, `verb`, `ok`, `addon`, `granularity`, `rows`. Each row has `slug`,
  `tenant`, `group`, `ok`, then `stats`, `entity` + `edges` (neighbors), or `files`, or an `error {kind, message}`. Exit
  codes: 0 every row ok; 2 unusable invocation (`usage`, `config`, `tenant`); 3 the selected add-on
  cannot answer (`addon_unavailable`, `unsupported`: unknown, not built, or verb unsupported);
  4 document complete but a row failed (`unowned_store`, `foreign_slug`, `invalid_slug`,
  `backend`, `timeout`, `contract`); 1 anything else. Every non-zero exit still prints a document
  with `ok: false` and repeats the message on stderr. `tests/fixtures/graph_query_docs.json` is the
  golden document per verb and add-on: Rust asserts it produces them, Python that it parses them.
- **Scope differs by add-on, and says so.** `granularity` is `slug` where the add-on has
  `scope:slug` (sqlite: one `(tenant, slug)` store) and `tenant` where it has only `scope:tenant`
  (graphiti `stats` and `neighbors`: the tenant's whole group, slug ignored, run once per tenant
  and counted once per tenant in `totals`). `synced-files` and `evidence` are per store in both:
  graphiti reads the writer's `insert_state.json` / `sync_state.json` for the store and
  checks the done episode uuids inside the group.
- **Evidence.** `evidence` returns, per file, `state` (`indexed`, or `partial`), the entities the
  file names, and `synced_at` / `content_sha256` from `synced-files`. sqlite: `indexed` is a row
  with the sync marker, `partial` a row without it. graphiti: `indexed` when the writer's done
  uuid exists in the group, `partial` when the state says done but the group has no such episode
  (what `graph_maint --reinsert-missing` repairs). Graphiti batches per tenant: two statements
  per tenant, whatever the number of its stores, scoped by `group_id`, with no `$slug`.
- **The helper** (`engram_graph_query.py`) finds the binary at `$ENGRAM_GRAPH_QUERY`, else
  `<ENGRAM_BIN or ~/.claude>/rust/engram-graph-query`, and nowhere else. It always sends
  `--slug=<s>` (every slug starts with `-`), adds `--tenant=` only when the caller passes one, and
  sets `ENGRAM_BIN` in the child when the parent has none (Python falls back to the passwd home
  where Rust falls back to `/`, and a Graphiti store with a missing state directory reads as
  "nothing synced"). It compares `contract` with `engram_addons.GRAPH_CONTRACT_VERSION`. Every
  way the graph cannot be asked is an explicit exception: `GraphQueryUnavailable` (no binary, a
  binary older than the verb or flag, a crash, a timeout, non-JSON, a contract mismatch),
  `GraphQueryRefused` (exit 3, the message is the operator hint), `GraphQueryUsage` (exit 2).
  A binary from before this seam is the first case, with "re-run install.sh". There is no stdlib
  fast path (a spawn is about 11 ms; a second copy of the scoped SQL is what the unscoped reads
  were). `is_stale(path, synced)` is tri-state: sha256 against `content_sha256`, else mtime
  against `synced_at`, else `None`, which no caller counts as stale.
- **Atlas** loads the helper from `ENGRAM_BIN` only, non-fatally, so the helper and the binary
  always come from the same install. It sends only the stores a tenant owns (every store when
  untenanted). Coverage is computed for every owned store with one `evidence` call, cached with
  the 15 s snapshot; the Pending page makes one `synced-files` call (4 s budget) cached for 15 s,
  so its 5 s poll asks the graph at most once per 15 s. Statuses are `indexed`, `unindexed`,
  `stale` (edited since the sync), `incomplete` (a `partial` row) and `unknown`; shared-entity
  edges join memories of one store and never cross a store or a tenant. A graph that cannot be
  asked is a warning and `unknown` coverage (the Pending page shows the store as unmeasured), never a
  count of zero. `_graph_project()` and its `-root`
  literal are gone, so Atlas no longer reads the pin. Atlas serves only its own checkout's
  `atlas/dist`; the installer warns when a unit runs another checkout's `atlas_api.py` or
  when the bundle is missing, and never builds, places or restarts Atlas.
- **The one-store API.** `GET /api/graph/stats?scope=store|all` (default `store`) and
  `GET /api/graph/neighbors?entity=` answer for the active store, the owner of `_slug()` plus that
  slug. `scope=all` passes every store on disk and returns `totals`, `stores` and `skipped`
  (`unowned_store` and `invalid_slug` rows only); any `backend`, `timeout` or `contract` row is a
  503, never a partial sum. Usage is 400, a refusal 501, an unavailable graph 503
  `graph unavailable: <why>`. `/api/health` reports the selected add-on name under `graph`.
- **The TUI** asks for the active store with a 3 s budget (about 5 s with the helper's grace) and
  prints `N memories, E entities, F facts (<addon> graph[, tenant-wide])`. It resolves the pinned
  slug once, before curses: an installed `engram_tenant.py` without `pinned_slug` exits with
  instructions when `engram.env` has a pin line, and carries on when it has none.
- **Config editors.** The Rust editor and Atlas offer every graph add-on (`graph_addons`: name,
  summary, compiled, selected, feature). An unchanged selection saves and writes no graph key. A
  change needs `confirm_graph_switch` naming the target, checked server-side; an unknown target is
  refused; a target that is not built but names a feature (`graphiti` or `neo4j` on a default build)
  is accepted with a warning that it takes effect
  after `install.sh` rebuilds. Only the key in use is written (`addons.graph` canonical, or
  `graph.backend` in its legacy spelling via `GraphAddon::graph_backend_value()`); `addons.graph`
  is never created in a file that lacks it. The Python fallback (Rust API down) saves only an
  unchanged selection and refuses a change.
- **Not done.** `engram-graph-query` has no `pending-count` or `info` verb and no HTTP route; the
  binary never derives a store from the cwd or the environment. The one-store API's active store is
  `$CLAUDE_MEMORY_SLUG`, else the slug derived from `HOME` (`_slug()`), so that environment chooses
  the store and tenant `/api/graph/stats` answers for; Atlas names stores explicitly.

## 4b. The vector index (Qdrant or embedded SQLite) — OPTIONAL
A second, independent index over the same `.md` store, for dense semantic search and
fast (ANN) dedup. **Off by default**; enable with `./install.sh --vector`. With it
disabled or its store unreachable, engram falls back to pure markdown (the in-memory
cosine duplicate finder + graph recall) — nothing breaks.

**The seam (`engram-vector`).** Two traits split by corpus, both extending `VectorBackend`
(identity and `ensure`, the dimension-checked create): `MemoryVectors` (`search`, `upsert`,
`delete`, `is_current`, `files`, `count`; one point per memory file) and `WikiVectors`
(`upsert_chunks`, `prune_chunks`, `wiki_documents`, `delete_document`, `search_chunks`; N chunks
per document). They are declared with `-> impl Future + Send` and implemented with `async fn`,
the way the graph's traits are: the backend set is closed and compiled in, so there is no
`dyn` and no `async_trait`. `QdrantStore` is the reqwest client engram always had, behaviour
unchanged; `SqliteStore` is the embedded one. Callers never name either: `VectorStore` is a
holder over a private enum, built by `VectorStore::connect(config, config_path, tenant, corpus)`
from `addons.vector`, which forwards every call to the trait method of whichever it holds. One
holder addresses one tenant's one corpus, so the tenant boundary stays "name the collection (or
the file), do not forget a filter". The legacy ops that only Qdrant has (`migrate_points`, for
the 1.x tenancy migration) stay inherent on `QdrantStore`.

**`SqliteStore`** is a brute-force cosine over f32 BLOBs, because engram stores are small
(hundreds of memories; a vault of a few thousand chunks): vectors are stored L2-normalised
little-endian, so a cosine is a dot product streamed straight out of the page cache with no
decode, and the top hits are picked with a partial sort. There is no ANN index, no extension and
no new dependency (the workspace already bundles `rusqlite`). One file per tenant and corpus
(`index/vector-<collection>.db`, the collection name percent-encoded; `engram_paths::vector_db_path`
and the Python twin `engram_addons.vector_db_name` are pinned equal by the shared fixture); WAL, a
`schema_version` table (a newer file is refused untouched) and a `meta` table holding the corpus
and the dimension. The store opens lazily: a read of a file that does not exist answers empty and
creates nothing, the first write lays everything out. The guards are Qdrant's (dimension refusal
until `--rebuild`, the embedding-space filter on every search, slug scope, the cosine floor, the
caller's 64-hit score window), pinned by one conformance suite that runs the same scenarios
against both stores (`crates/engram-vector/tests/conformance.rs`; the Qdrant half runs when
`ENGRAM_TEST_QDRANT_URL` is set, as the Neo4j suite does for its server). The SQLite store has
no Python reader, so the Python vector tooling is Qdrant-only and reports it (CONFIG.md, "Vector
add-ons").

- **Qdrant** (loopback, via `vector/docker-compose.yml`), driven natively by
  `qdrant-client` on the Python side. Embeddings route through `engram_llm.embed()` (768-dim), the
  *same* space as the graph — so there is one embedding stack, not two.
- `vector_store.py` (`EngramVectorStore`) maps one `.md` → one point with a deterministic
  uuid5 id (re-insert upserts, never duplicates); payload carries `{file, name,
  description, type, slug, sha}` for filtered search/delete and staleness checks.
- `vector_sync.py` is the sha-synced orchestrator (`--insert`/`--rebuild`/`--delete`/
  `--status`). `save_memory.sh`/`delete_memory.sh` fire
  best-effort, non-blocking single-file syncs; the daemon does the bulk cadence.
- The light pass (`memory_light_curate.py`) uses Qdrant ANN for the duplicate finder
  when enabled (O(n·log n)), falling back to the O(n²) cosine loop otherwise.
- Authority model: **.md-authoritative**. Qdrant is a *rebuildable* index — losing it
  never loses a memory; `--rebuild` regenerates it. `ensure_collection` guards against an
  embedding-dim mismatch (model swap → rebuild).
- **How Claude consumes it**: `vector_mcp_server.py` exposes `memory_vector_search` and
  `memory_vector_stats` (`engram-vector`) for raw inspection; recall itself is served by
  `engram-rust`. Vector search takes a `type` filter and scopes to the current store `slug`
  by default (`recall.scope_to_slug`).

## 4c. Hybrid recall (Reciprocal Rank Fusion)
engram has three recall paths — **graph** (associative/temporal), **vector** (dense
semantic), and **keyword** (BM25 lexical, `bin/memory_keyword.py` — pure-python over the
`.md` store, catches exact ids/ports/paths embeddings blur). `memory_recall_hybrid` fuses
them into one ranking with **RRF** (`bin/memory_fusion.py`): each memory scores
`Σ weight/(k_rrf + rank)` across the rankers that returned it, keyed by the `.md` filename
(the shared join key: Qdrant payload `file`, graph `e.file`, keyword over filenames).
- **Where it runs**: the full 3-way tool (`memory_recall` / `memory_recall_hybrid`) lives on
  the **engram-rust** (`engram-mcp`) server, which embeds the query **once** and degrades to
  keyword+vector on no-graph installs. It is the single recall path. `engram-graph` and
  `engram-vector` deliberately no longer expose recall: each ran its own graph/vector legs
  and re-embedded the query, so a recall driven through one of them plus engram-rust called
  the embedding model twice for the same text. They keep only their unique tools
  (vector: raw search/stats). The TUI calls the Rust recall, so there is one embedding per
  query.
- **Graceful degradation**: each ranker is independently try/excepted — a disabled/down
  vector store or graph simply drops out of the fusion; keyword is effectively always there.
- **Config**: `recall.hybrid` (`k_rrf`, `default_k`, per-ranker `weights`) +
  `recall.scope_to_slug` in `engram.yaml`.
- **Reranking (optional, `addons.rerank`)**: RRF is rank-only, so it cannot say that nothing
  is relevant. With the `rerank/llama_cpp` add-on selected, the fusion is sized for
  `max(k, rerank.candidates)`, the top `candidates` fused memories are sent with the prompt to
  a cross-encoder (`POST /v1/rerank`, `engram-models::rerank`; llama-server `--reranking`
  serving bge-reranker-v2-m3 is the reference) and come back sorted by their relevance score
  (`results[].rerank_score`); `rerank.min_score` can then drop the weak ones. The pipeline is
  fuse -> rerank -> min_score -> the hook's cosine floor -> take `k` (`engram-hybrid`
  `rerank.rs`; the hook takes `k` after the floor, via `recall_fast_pool`). The stage is
  advisory: a timeout (its own deadline, also capped by what the prompt hook's
  `inject.timeout_ms` has left after the legs), an HTTP error or a reply that does not score
  every candidate keeps the fused order and records the reason in `legs.rerank`; with the
  add-on off nothing in the output changes. The shadow floor log (`floor.jsonl`) carries each
  item's `rerank_score` and whether it was injected, so the effect can be measured offline
  (`tests/recall_eval/rerank_sim.py`).

## 4c-bis. Recall telemetry (the `observe` add-ons)
A recall that silently degrades (a vector leg timing out, a graph that was never built) still
returns something, so it needs its own trace. The `observe` add-on kind (`addons.observe`, a set,
default empty) adds two pieces. `log` has each recall measure itself (`Output::trace`: per-leg
latency and hit counts; `observe::classify_leg` turns the free-text leg statuses into
`ok|timeout|error|skipped|disabled` plus a closed reason) and the caller (the hook, `engram-mcp`,
`GET /api/v1/recall`) append one content-free JSON line to `<log dir>/observe/recall.jsonl`:
counts and closed words, never prompt or memory text, best effort and never failing the recall.
`prometheus` serves `GET /metrics` on `engram-app` by reading that file back, because the hook
and the MCP server are separate short-lived processes that no in-process counter could see.
Atlas's **Recall health** page summarises the same file. Code: `crates/engram-hybrid/src/observe.rs`
and `observe/metrics.rs`; selection: `Config::observe_selection`, mirrored by `bin/engram_addons.py`
and pinned by `tests/fixtures/observe_cases.json`.

## 4d. The wiki corpus (Obsidian) — OPTIONAL

The wiki is an **add-on** (`wiki/vault` in the registry, §4a), always built and switched by
`addons.wiki` (`auto` | `true` | `false`). Unlike the graph add-ons it is a mode, not a
selection, and it resolves per tenant: `on(tenant) = mode in {auto, true} AND the tenant
declares a vault`. One rule, read by four authorities that a shared fixture
(`tests/fixtures/addon_aliases.json`) keeps equal: `Config::wiki_selection` / `Tenant::wiki_gate`
(Rust: the MCP server, the indexer and `addons list`), and `bin/engram_addons.py` (the daemon,
Atlas and the installer's fallback). The reading never fails a config load: a value that is not
a mode puts the wiki off and is reported. The switch takes effect without a restart where a
process re-reads the config (the MCP server on each call, the daemon on each tick), and turning
it off deletes nothing: vaults, collections, editors and binaries stay.

A **third** index, over a different shape of document. Memories are atomic facts,
one file one vector. A wiki page is the opposite: long, sectioned, and useless as a
single vector — the memory indexer truncates a body at 1,500 bytes, so the rest of
a 4,000-word runbook is simply not indexed.

- One Obsidian vault per **tenant** (`tenants.<name>.vault`), indexed read-only
  except for one agent-writable subtree (`_agent/` by default).
- `engram-wiki` walks, parses and chunks; `engram-wiki-index` embeds and stores.
  Chunking is heading-aware and every chunk carries its breadcrumb
  (`Page > Section > Subsection`) into the embedding, because a chunk is retrieved
  alone and needs to say what it is about.
- Its own Qdrant collection per tenant (`engram_wiki__<tenant>`; under `addons.vector: sqlite`
  its own file, `index/vector-engram_wiki__<tenant>.db`), never shared with
  memories: a 40-chunk page would otherwise outvote every memory in one ranking,
  and the prompt hook injects from memory recall on every prompt.
- Authority model: **vault-authoritative and rebuildable**, like Qdrant for
  memories. Losing the index loses nothing; `--rebuild` regenerates it. Freshness
  folds in the embedding space and the chunker version, so a model swap or a
  boundary change invalidates stored chunks instead of leaving them stale.
- **How Claude consumes it**: `wiki_search` finds sections, `wiki_fetch` returns
  the surrounding document within a budget, `wiki_write` files a note into the
  agent subtree (redacted before the bytes reach disk, and a path that looks like
  a credential is refused). The three tools are listed by `engram-mcp` only where
  the wiki is on for the tenant, and each call re-checks the gate against the
  config as it is then; an install with no vault lists exactly the two recall
  tools. What `wiki_search` and `wiki_fetch` return is redacted too: the vault is
  hand-written and was never screened at save time. Memory recall is
  untouched — wiki is retrieved on demand, never injected per prompt.
- **Who follows the switch.** `engram-wiki-index` runs `Tenant::wiki_gate` before it
  opens a socket and exits 4 while the wiki is off for the tenant, so no manual run
  can create or recreate a collection. The daemon's `wiki` task spawns it only for
  wiki-on tenants; a child exit 4 is a parser disagreement and a failure, never a
  skip. `install.sh` reads the switch before it places a file, refuses
  `--silverbullet` while it is off, and installs `engram-wiki-index` only where the
  wiki is on or a copy exists. Atlas reports `wiki` per tenant and returns a
  `wiki_url` only for a tenant it is on for.

## 4d-bis. The editor layer (SilverBullet) — OPTIONAL

The vault (§4d) is plain markdown on a headless server, which raises "how does a
human edit it remotely". **SilverBullet** answers it without a sync layer: it is a
server-first editor that serves a server-side directory over the browser, so it
edits the SAME files engram indexes. One instance per tenant (isolation at the
container-mount layer — each sees only its own vault), loopback-bound behind the
Traefik gateway over the tailnet, work vaults read-only by default. engram stays
the indexer and the agents' writer; SilverBullet is the human's editor. The only
file it writes into a space is `.silverbullet.auth.json`, a dotfile the walker
already ignores. See `silverbullet/README.md`.

## 4e. Tenants (agent identities)

A **tenant** is one agent's world: the memory stores it owns and the vault it
reads. The rule it enforces is absolute — a work agent must never recall a homelab
memory or wiki page.

- Qdrant: a collection per tenant, named from the resolved tenant, so reaching
  another identity's vectors requires *naming* its collection rather than
  forgetting a filter. The SQLite vector store keeps the property physical: a file
  per tenant and corpus, named from the same collection name.
- The SQLite graph: `tenant` and `slug` columns on every table, in every query.
- The markdown store is read off disk, where no database filter would help, so a
  slug belonging to another identity is refused rather than filtered.
- **The identity follows the store.** The slug→tenant mapping is operator-declared
  and total, so naming a store determines the identity. `--tenant` is needed only
  where no store can be determined (the API service), and an unclaimed store is
  refused rather than adopted.

## 4f. Clients: Claude Code and Codex

Claude Code is the native client: its project directory is a store, its
transcripts are what harvest reads, and install.sh registers the MCP servers and
hooks in `settings.json`. **Codex** gets the same recall through
`bin/engram_codex.py`:

- **Recall.** The `engram-rust` MCP server and the Rust prompt hook, both run
  with `--nearest-store`. Codex has no per-directory memory, so a session
  resolves to the nearest store a tenant claims at or above its cwd, never a
  catch-all ancestor.
- **Hook gating.** `--interactive-only` keeps recall out of `codex exec` runs.
- **Harvest.** `memory_harvest.py --source codex` reads interactive rollouts from
  `$CODEX_HOME/sessions` and stages each one into the store it resolves to.

The isolation rule is unchanged: Codex can only ever land on a store some tenant
claims, so the tenant still follows the store. See CONFIG.md → Codex CLI.

## 4g. Store sync (`sync/git`) — OPTIONAL
The stores are the source of truth; everything else is derived. `addons.sync: git` (off by default)
adds an off-box, versioned copy of them: `bin/engram_sync.py` mirrors each owned store into a local
working repo (`~/.claude/sync/repo`, `<tenant>/<slug>/<file>.md`), refuses every file the secret
scanner flags (the gate `memory_stage_apply` uses; reported by path and line, never the value),
commits when something changed and pushes. It never force-pushes: if the remote moved it stops before
touching anything (exit 3) and leaves the choice to a human. `restore` writes one store, at any
commit, into an empty directory, or into the live store only when that is empty or after an
`engram_backup` backup. It sits beside the restic backup (encrypted, whole system, opaque) and the
graphiti add-on's `export/` (a local derived copy of one graph group): sync is the readable, diffable
history of the memories themselves, and the graph and vector indexes are rebuilt from it, not copied.
The daemon runs it as the `sync` task (79200 s).

## 5. The daemon (24/7) — `daemon/engram-daemon.py`
A supervisor that runs tasks on independent cadences (a due-check against
`daemon_state.json` means one timer yields per-task intervals):
`health` (backend + Qdrant when it is the selected store, Neo4j under graphiti) · `graph` (the selected add-on's
writer: `engram-native-graph-sync`, or `graph_sync.py --insert` under graphiti) ·
`vector` (`engram-index`, or `vector_sync --insert` on Qdrant without it; the embedded store takes `engram-index` only) · `maintenance` (light pass + pipeline,
gated) · `backup` · `sync` (`addons.sync: git` only) · `curate` · `export` / `reconcile` (graphiti only: a silent permanent
skip otherwise; `export` also needs `daemon.graphiti_export: true`) · `logs` (daily rotation of `~/.claude/logs/*.log`,
`logs.max_mb`/`logs.keep`). Two shapes: **systemd** user timer (`--once`)
or the **claude-only loop container** (`--loop`, `daemon/docker-compose.yml`).
Respects `local_enabled` and the dry-run gates.

## 6. File map
```
bin/      engine + engram_llm.py + engram-tui.py → ~/.claude/
crates/   the Rust engine: recall hook, MCP server, graph sync, index → ~/.claude/rust/
graph/    OPTIONAL graphiti add-on: writer, recall script, MCP tools, compose → ~/.claude/graph/ (+ venv)
bin/engram_codex.py  wires the Codex CLI (MCP, recall hook, AGENTS.md) → ~/.claude/
commands/ the 6 /memory-* slash commands                        → ~/.claude/commands/
vector/   OPTIONAL Qdrant: vector_store, vector_sync, mcp_server → ~/.claude/vector/ (+ venv)
daemon/   engram-daemon.py, systemd units, Dockerfile + compose
examples/memory/  synthetic seed memories (the AcmeCorp stack)
```
