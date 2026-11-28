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
  the only graph add-on built in today; see 4a). Memories, their extracted facts (each with an embedding) and typed triples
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

## 4a. Add-ons and the graph seam
An **add-on** is an optional piece of a build, named in one const registry
(`crates/engram-addons`, a leaf crate with no engram dependencies). A row says what it is
(`kind`: `graph` or `embed`), its canonical config name and legacy aliases, which Cargo
`feature` builds it, whether it is `compiled` in this binary, the `capabilities` it offers
(`scope:slug`, `fact_lookup`, `file_recall`, `native_write`, `writer_status`, `stats`,
`neighbors`) and the `contract_version` of its out-of-process JSON contract (0 = none).
Rows are always present; only `compiled` depends on features, so an add-on that is not built in
can still be listed and named in a hint. The table is a `const`, not a plugin loader: a new
add-on is a new row plus its code in the same PR, and the registry is closed at build time.

| kind | name | alias | built in |
|---|---|---|---|
| graph | `sqlite` | | always (the default) |
| graph | `neo4j` | `native` | no |
| graph | `graphiti` | `graphiti_compat` | no |
| embed | `onnx` | | with the `embed-onnx` feature (on by default in `engram-app`) |

- **Selection** is `ENGRAM_GRAPH_BACKEND` > `addons.graph` > `graph.backend` > `sqlite`,
  resolved by `Config::graph_selection` (never fails: an unknown name comes back as data).
  Python reads the same rule through `bin/engram_addons.py`; a shared fixture
  (`tests/fixtures/addon_aliases.json`) keeps the two copies equal. See CONFIG.md.
- **The graph seam** is three traits in `engram-graph` (`GraphRead`, `GraphWrite`,
  `WriterStatus`) that `SqliteGraph` implements. Callers hold a `GraphClient`, a facade over
  a private enum, and get one with `GraphClient::connect(&config, config_path)`, the single
  place the selection is turned into a backend. A phase that adds an add-on adds an enum arm
  and flips `is_compiled`; no caller changes. For sqlite the facade serves exactly what it served
  before (fact lookup, keyword and semantic file recall, the sync protocol); `stats` and
  `neighbors` are in the trait contract and the capability list, with no `GraphClient` caller yet.
- **Loads, refuses with a hint.** A selected add-on that is unknown or not built in does not
  make the config unloadable. `connect` returns `GraphError::AddonUnavailable` carrying an
  operator hint; the graph leg of recall puts it in its leg status and the other legs still
  answer; the sync exits non-zero; the daemon's graph job logs it and skips. The hint is
  source-aware (CONFIG.md "An add-on that is not built in"): a Graphiti graph is never
  pointed at `engram-graph-to-sqlite`, which copies only native `Engram*` graphs.
- **`engram-app addons list [--json]`** prints the registry, the build's `compiled` flags and
  the selection, and works with no config and no API token.
- **Embed.** `engram-embed` is the `onnx` embed add-on, built behind the `embed-onnx` feature
  (default on in `engram-app`; `install.sh` turns it off unless asked, because the prebuilt
  onnxruntime needs a newer glibc than EL9 has). Nothing selects it from `engram.yaml`.

## 4b. The vector index (Qdrant) — OPTIONAL
A second, independent index over the same `.md` store, for dense semantic search and
fast (ANN) dedup. **Off by default**; enable with `./install.sh --vector`. With it
disabled or Qdrant unreachable, engram falls back to pure markdown (the in-memory
cosine duplicate finder + graph recall) — nothing breaks.
- **Qdrant** (loopback, via `vector/docker-compose.yml`), driven natively by
  `qdrant-client`. Embeddings route through `engram_llm.embed()` (768-dim), the *same*
  space as the graph — so there is one embedding stack, not two.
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

## 4d. The wiki corpus (Obsidian) — OPTIONAL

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
- Its own Qdrant collection per tenant (`engram_wiki__<tenant>`), never shared with
  memories: a 40-chunk page would otherwise outvote every memory in one ranking,
  and the prompt hook injects from memory recall on every prompt.
- Authority model: **vault-authoritative and rebuildable**, like Qdrant for
  memories. Losing the index loses nothing; `--rebuild` regenerates it. Freshness
  folds in the embedding space and the chunker version, so a model swap or a
  boundary change invalidates stored chunks instead of leaving them stale.
- **How Claude consumes it**: `wiki_search` finds sections, `wiki_fetch` returns
  the surrounding document within a budget, `wiki_write` files a note into the
  agent subtree (redacted before the bytes reach disk). Memory recall is
  untouched — wiki is retrieved on demand, never injected per prompt.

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
  forgetting a filter.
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

## 5. The daemon (24/7) — `daemon/engram-daemon.py`
A supervisor that runs tasks on independent cadences (a due-check against
`daemon_state.json` means one timer yields per-task intervals):
`health` (backend + Qdrant when enabled) · `graph` (`engram-native-graph-sync`) ·
`vector` (`vector_sync --insert`, when enabled) · `maintenance` (light pass + pipeline,
gated) · `backup` · `curate` · `logs` (daily rotation of `~/.claude/logs/*.log`,
`logs.max_mb`/`logs.keep`). Two shapes: **systemd** user timer (`--once`)
or the **claude-only loop container** (`--loop`, `daemon/docker-compose.yml`).
Respects `local_enabled` and the dry-run gates.

## 6. File map
```
bin/      engine + engram_llm.py + engram-tui.py → ~/.claude/
crates/   the Rust engine: recall hook, MCP server, graph sync, index → ~/.claude/rust/
bin/engram_codex.py  wires the Codex CLI (MCP, recall hook, AGENTS.md) → ~/.claude/
commands/ the 6 /memory-* slash commands                        → ~/.claude/commands/
vector/   OPTIONAL Qdrant: vector_store, vector_sync, mcp_server → ~/.claude/vector/ (+ venv)
daemon/   engram-daemon.py, systemd units, Dockerfile + compose
examples/memory/  synthetic seed memories (the AcmeCorp stack)
```
