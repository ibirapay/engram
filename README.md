<p align="center">
  <img src="assets/engram-logo.svg" alt="engram — neuro-inspired memory for AI agents" width="840">
</p>

<p align="center"><b>Neuro-inspired memory for AI agents.</b><br>One local memory that Claude Code, opencode and Hermes Agent share.</p>

An *engram* is the physical trace a memory leaves in the brain. This is that, for your
AI: a local-first memory system that *encodes* what you do, *consolidates* it into
durable knowledge, *fixates* what proves true, and *recalls* it associatively — so
your agents remember your projects, your infra, and your preferences across sessions,
**and across agents**: what you taught one is recalled by the others.

| Agent | Recall (MCP tools) | Automatic recall on every prompt | Learns from its sessions (harvest) | Installer |
|---|---|---|---|---|
| **Claude Code** | `engram-rust` | `UserPromptSubmit` hook | transcripts (`~/.claude/projects`) | registers MCP, hooks and `/memory-*` commands |
| **opencode** | `engram` | `engram-recall` plugin (`integrations/opencode`), plus an `AGENTS.md` block on how to save | sessions from `opencode.db` | `opencode mcp add`, the plugin, the `memory-*` skills and commands, the `AGENTS.md` block |
| **Hermes Agent** | `engram` | `pre_llm_call` hook (`integrations/hermes/engram-recall-hook.py`), plus a `SOUL.md` block on when to recall and how to save | sessions from `~/.hermes/state.db` | `hermes mcp add`, the hook (one-time consent: `hermes --accept-hooks`) and the `SOUL.md` block |

Every agent reads and writes the same Markdown store through the same Rust recall, and
each one's conversations feed the same encode, consolidate, fixate pipeline. Missing an
agent? The core is agent-agnostic: an adapter is an MCP registration plus a way to hand
the prompt to `engram-recall-hook` and the transcript to the harvester.

It's not a flat notes file. It's a pipeline modeled on how human memory actually works:

| Human memory | engram |
|---|---|
| **Encoding** (sensory → short-term) | `harvest` — pull durable candidate facts from session transcripts |
| **Working memory** | `.staging/` — quarantined candidates, not yet trusted |
| **Systems consolidation** (hippocampus → neocortex) | `/memory-curate` — cluster narrow facts into class-level "umbrella" memories |
| **Long-term potentiation / reconsolidation** | `/memory-fixate` — memories graduate *suspect → provisional → corroborated → fixed* |
| **The forgetting curve / schema abstraction** | `distill` — compress clusters, drop noise (verbatim hard-facts preserved) |
| **Associative recall** | a **SQLite knowledge graph** (one local file) of typed triples + embedded facts — semantic + multi-hop + temporal |
| **Immune system** | an injection guard that quarantines suspicious/poisoned memories |

Your memories are plain Markdown files (`.md`) — the source of truth, readable and
git-friendly. The graph is a continuously-synced *index* over them.

## How it works — the lifecycle of a memory

engram is a pipeline, not a notes file. A fact moves through stages; you (or the
daemon) drive it forward, and it earns trust as it goes:

1. **Encode** — a Stop hook *harvests* durable candidate facts from the session
   transcript into `.staging/` (quarantined, not yet trusted).
2. **Graduate** — candidates that pass provenance + dedup + injection checks become
   real `.md` memories. Off by default: the pipeline prepares, a human approves.
3. **Consolidate** — `/memory-curate` clusters narrow, overlapping facts and merges
   them into class-level "umbrella" memories; stale ones are pruned.
4. **Fixate** — `/memory-fixate` scores each memory (age + how often it recurs + how
   many distillations it survived + injection-suspicion) and graduates it
   *suspect → provisional → corroborated → fixed*. Trusted memories get distilled
   tighter and reviewed less often; suspect (possibly-poisoned) ones are gated through you.
5. **Recall** — the `.md` store is continuously synced into a **SQLite graph** and a
   **Qdrant vector index**. At query time engram fuses graph (associative/temporal) +
   vector (semantic) + keyword (BM25) via Reciprocal Rank Fusion, so Claude loads only
   the memories relevant to the task instead of the whole store.

The `.md` files are always the source of truth; the graph and vector index are
**rebuildable indexes** over them. Everything runs locally, and every automated
mutation is **dry-run + human-approved**.

---

## Why you'd want it
- **Persistent project memory** — Claude recalls your architecture, gotchas, and decisions instead of re-learning them every session.
- **Associative recall** — ask "what depends on `db-1`?" and the graph traverses across many memories; semantic search finds the right memory even with no keyword overlap.
- **Runs on your terms** — local Ollama (GPU) *or* Claude-only (no GPU). Your data stays on your machine unless you opt into sync.
- **Safe by default** — every automated mutation is dry-run + human-approved.

## What it costs you — measured

Auto-recall runs on **every prompt**, so it has to be cheap in both wall-clock and
context. Numbers below are from a real ~1,260-memory store (Qdrant on another host, an
embedding server on another host, the graph in a local SQLite file), measured end to end
on the prompt hook (`engram-recall-hook`, a static Rust binary):

| | time |
|---|---|
| **Auto-recall hook, end to end (median)** | **~0.2s** |
| ├ embedding the prompt (remote server) | 0.03s |
| ├ Qdrant vector search | 0.005s |
| ├ keyword leg (persistent SQLite index, same BM25 as before) | a few ms |
| └ graph facts (local SQLite) | a few ms |

The hook used to read and tokenize every memory file on every prompt (0.86s median on this
store) and then ask a graph database over the network (0.5s for one query). It now ranks from
an index kept next to the config and asks a local file, so there is no venv, no daemon and no
server in the path.

**Context cost is bounded, not per-prompt.** Auto-recall injects names and one-line
descriptions only — never memory bodies — and never injects the same memory or graph
fact twice in a session:

| session | naive re-injection | engram (deduped) |
|---|---|---|
| 100 prompts, k=4 | ~25,000 tokens | **~500-800 tokens** |

Recall converges: the first prompts about a topic pay for it, the rest are free. A
long session ends up having loaded ~15-30 unique memories in total.

```bash
# time the whole hook against your own store
echo '{"prompt":"how does X work","session_id":"bench"}' > /tmp/prompt.json
time ~/.claude/rust/engram-recall-hook < /tmp/prompt.json

# what would the hook inject for a prompt, and which legs answered?
~/.claude/rust/engram-recall --fast "how does X work" --k 4
```

## Backends — pick what your hardware allows
- **`ollama`** — local models on a GPU box, free + private. Choose a `tier` for your VRAM (`cpu`/`small`/`medium`/`large`).
- **`claude`** — no GPU: an always-on loop container runs the pipeline via the `claude` CLI. Cost = Claude usage instead of a GPU.
- **`llama_cpp`** — an OpenAI-compatible `llama-server` endpoint. Generation and embeddings can run on separate servers, which is useful when a reasoning model and BGE-M3 live on different GPU services.

Embeddings remain local: Ollama, CPU `fastembed`, or a llama.cpp/OpenAI-compatible endpoint. The graph never needs a paid embeddings API.

### llama.cpp with a dedicated embedding server

Engram supports `llama-server`'s OpenAI-compatible `/v1` API. Keep generation and
embedding configuration independent; for example, a reasoning server can live on
port 8090 while BGE-M3 serves embeddings on port 8091:

```yaml
backend: llama_cpp
llama_cpp:
  url: "http://10.0.0.101:8090/v1"
  model: "qwen3-35B-A3B"

embed:
  provider: llama_cpp
  url: "http://10.0.0.101:8091/v1"
  model: "bge-m3"
  dim: 1024
```

The embedding server must provide `POST /v1/embeddings`; generation uses
`POST /v1/chat/completions`. Confirm the model alias with `GET /v1/models`.
**Changing an embedding model, dimension, normalization, or query/document prefix
creates a new embedding space and requires rebuilding the Qdrant index and the graph.**
Do not silently fall back from BGE-M3 to Nomic (or vice versa): equal dimensions do
not make vectors compatible.

### Rust recall and model API

The Rust workspace owns the fast recall path: Markdown BM25, OpenAI-compatible
embeddings, Qdrant search/indexing, SQLite graph ranking, the prompt hook, and
the MCP `memory_recall_hybrid` tool. It also exposes a loopback-only service:

```bash
cargo run -p engram-app --bin engram-app -- --config ~/.claude/engram.yaml
# printf is a shell builtin, so the token never appears in a process's argv
curl -H @<(printf 'Authorization: Bearer %s' "$(cat ~/.claude/engram-api.token)") \
  http://127.0.0.1:8787/api/v1/status
cargo run -p engram-app --bin engram-index -- --rebuild
```

`/api/v1/status` reports configured and observed reasoning/embedding models.
`/api/v1/config/editor` provides revision-protected validation and saves for the
Atlas configuration screen. The installer places these binaries in
`~/.claude/rust/` and enables `engram-api.service` for systemd installations.

Both local APIs (this one and the Atlas on `:8765`) require a shared token, created
0600 at `~/.claude/engram-api.token` by whichever server starts first
(`ENGRAM_API_TOKEN_FILE` overrides the path). Scripts send
`Authorization: Bearer <token>` (from a file or stdin, never on the command line,
where `ps` shows it to every user); in the browser, paste the token into the form
at `http://127.0.0.1:8765/login` once and an HttpOnly, SameSite=Strict cookie
takes over. The token is never accepted in a URL. A loopback bind is not a barrier on its own: a web page can
DNS-rebind its own name to 127.0.0.1. If you expose the Atlas through a reverse
proxy, terminate TLS there; the token travels on every request.

---

## Quickstart

```bash
git clone https://github.com/pagcoinbr/engram.git
cd engram

# interactive — it asks: backend, tier, storage, daemon, graph
./install.sh

# or non-interactive, e.g. a no-GPU setup with the always-on container:
./install.sh --backend claude --storage local --daemon docker --graph --yes
```

The installer copies the engine into `~/.claude`, writes `engram.yaml`, registers the
`/memory-*` commands + the graph recall MCP server, and (optionally) sets up the 24/7
daemon. Restart your agents (Claude Code, opencode) afterward so they load the new commands, plugin and MCP servers.

**Keeping or using a Graphiti graph (opt-in).** The default graph is SQLite. If you want the Graphiti
knowledge graph in Neo4j instead (or already have one), install with
`./install.sh --graph-addon graphiti` on a fresh box, or set `addons.graph: graphiti` in an existing
`engram.yaml` and re-run `./install.sh` (it never edits your config). The installer builds the
binaries with the `graphiti` Cargo feature, installs the Python writer into `~/.claude/graph/`, builds
its venv with `uv` (an existing venv is never recreated), starts Neo4j with `docker compose` and
registers the `engram-graph` MCP server. See [CONFIG.md](CONFIG.md#the-graphiti-add-on).

> **Python 3.10 or newer** runs the engine (3.12 recommended). `install.sh` checks it before
> building or placing anything; on a host whose `python3` is older, name a newer one with
> `ENGRAM_PYTHON=/usr/bin/python3.12 ./install.sh ...` (the daemon unit is written with it).

> **Trying it without touching an existing `~/.claude`?** Install into a sandbox:
> `ENGRAM_CLAUDE_HOME=~/engram-sandbox/.claude ./install.sh --yes`

## Updating an existing install

`install.sh` is **idempotent — re-running it is the updater.** It refreshes the code
in `~/.claude`, **preserves your `engram.yaml` and your `daemon.env` secrets** (the ccg
key, the Telegram token), and re-registers the MCP servers without duplicating them.

`update.sh` wraps it with the steps a bare re-run misses, **dry-run by default**:

```bash
cd engram
./update.sh            # shows the incoming commits and the plan; changes nothing
./update.sh --apply    # pull + reinstall + restore overrides + rebuild Atlas + verify
# then restart Claude Code / opencode so they reload the commands, plugin and MCP servers
```

- **Safe pull:** fast-forward only; refuses a diverged tree. A dirty tree is refused
  unless you pass `--stash` (the edits are stashed under an `engram-update-…` name and left
  there; the update never re-applies them). Deploys the default branch, or the branch
  `--branch <name>` names, which must be the one checked out.
- **Same daemon mode:** re-runs `install.sh --yes --daemon <mode>` with the mode the box
  already uses (`systemd` when the user `engram.timer` or the system-wide
  `engram-daemon.service` is enabled, else `none`), so a manual-only box is never switched
  back to a scheduled one. Override with `--daemon`; pass extra installer flags after `--`.
- **Preflight:** every `engram*.service` unit, user or system, must run an `ExecStart`
  program that exists, and a Python one must be 3.10 or newer; `--apply` refuses until
  they do (the dry run lists them). Unless `ENGRAM_PYTHON` is set, `install.sh` is given
  the interpreter the daemon unit already runs.
- **Local overrides:** every file under `~/.claude/engram-local-overrides/` is copied back
  over `~/.claude` after the install (e.g. a hand-customised
  `commands/memory-reformat.md`), which a reinstall would otherwise overwrite.
- **Atlas and Rust API:** rebuilds the Atlas (`npm ci`, only when `atlas/` changed) and
  restarts every unit that runs `atlas_api.py`, and `engram-api` when it is active, each in
  the scope it lives in (`systemctl --user` or system; a system unit it cannot restart is
  reported with the `sudo systemctl restart` to run).
- **Verified:** runs the registered recall hook on a probe prompt and checks the Atlas
  answers; exits 1 with the rollback command if either fails.

By hand, without the wrapper:

```bash
cd engram && git pull            # get the new code
./install.sh                     # re-run: refreshes ~/.claude, keeps your config + secrets
systemctl --user restart engram.timer   # (systemd daemon) pick up the new code
```

Two things to do by hand after an update:

1. **New config keys.** Because your `engram.yaml` is preserved, keys added since you
   installed are *not* injected — they fall back to safe code defaults, but you won't
   get new features/cadences until you opt in. The installer prints which top-level keys
   are new; diff `engram.yaml.example` against your `~/.claude/engram.yaml` and add the
   blocks you want (e.g. `auto_curate`, `telegram`, `review_gate`, `harvest.idle_minutes`,
   `daemon.intervals`). See **AUTONOMY.md** for what each does.
2. **Vector re-index (only if crossing the body-embedding change).** Older installs
   embedded titles only; run once so recall uses full-body vectors:
   `~/.claude/vector/venv/bin/python ~/.claude/vector/vector_sync.py --rebuild`.

Nothing destructive turns on from an update: the risky autonomy flags
(`auto_graduate`, `auto_curate`, `skill_autoinstall`) stay at whatever you had, and
ship **off** by default.

## How Claude uses it

### Commands
Run in any Claude session. Each is **dry-run first** — it shows a plan and you approve before anything is written or deleted.

| Command | What it does |
|---|---|
| **`/memory-checkpoint`** | Review the current session and save any new, durable facts as memories (dedup-aware). |
| **`/memory-curate`** | *Systems consolidation.* Cluster narrow / overlapping facts and merge them into class-level "umbrella" memories; prune the stale ones. |
| **`/memory-fixate`** | *Long-term potentiation.* Score memories (age + recurrence + distillation-survival + injection-suspicion), distill/merge the trusted ones, and gate suspect (possibly-poisoned) memories through you. |
| **`/memory-reformat`** | Rewrite memories into the canonical **Summary → Index → Body** shape so each file is graspable at a glance (facts preserved, nothing dropped). |
| **`/memory-clean-review`** | Walk the store file-by-file with you deciding **keep / edit / delete** on each — fully human-driven. |
| **`/memory-to-skill`** | Promote a high-trust, frequently-recalled *procedural* memory into a first-class Claude Code skill. |

### Recall — how the right memories reach your agents
- **Auto-recall** (the `UserPromptSubmit` hook): every prompt gets the memories that match it injected automatically — no waiting for Claude to think of calling a recall tool. Names + one-line descriptions only, **at most once per memory per session**, ~0.3s, fail-open. The installer uses the Rust hook when available. Off with `recall.inject.enabled: false`.
- **Rust hybrid recall** (`engram-rust` MCP): `memory_recall_hybrid` fuses Markdown, Qdrant, and SQLite-graph rankings via Reciprocal Rank Fusion. Native triples use a controlled relation taxonomy, temporal state, and confidence quarantine.
- **Hybrid recall** (`memory_recall` / `memory_recall_hybrid`, on the `engram-rust` MCP): the single recall path — fuses graph + vector + keyword (BM25) into one ranking via Reciprocal Rank Fusion, keyed by the memory filename, embedding the query once. Degrades to keyword+vector when no graph is installed. Each ranker degrades independently; optional `type` filter.
- **Graph**: lives in `~/.claude/index/graph.db`; the Python `engram-graph` MCP server was removed in 1.6.0 (recall is on `engram-rust`). With the opt-in `neo4j` add-on (`addons.graph: neo4j`, built with the `neo4j` Cargo feature) the same graph lives in a Neo4j server several hosts can share, with the same recall. With the opt-in `graphiti` add-on (`addons.graph: graphiti`) the graph is a Graphiti graph in Neo4j instead and `engram-graph` is back, with `memory_search_facts`, `memory_neighbors` and `memory_stats`; recall itself is still on `engram-rust`.
- **Vector inspection** (the optional `engram-vector` MCP): `memory_vector_search`, `memory_vector_stats` — raw dense-search debugging ("is there a memory about X") and index stats via Qdrant. Off by default; enable with `./install.sh --vector`.

- **Other agents** (`opencode`, `hermes`): if the CLI is on `PATH` the installer registers the `engram` MCP server with it (`--no-opencode` / `--no-hermes` skip it). opencode also gets the `engram-recall` plugin, so recall happens on every prompt; Hermes gets a managed block in its `SOUL.md` that teaches it when to recall and how to save. A **local Ollama model** driven through Hermes can therefore recall your memories from the terminal: `hermes -z "recall what you know about X"`. Their sessions are exported to `<store>/.sources/` (`bin/engram_sources.py`: user and assistant text only, no tools, reasoning, sub-agents or cron) and harvested like Claude Code transcripts.

### Codex CLI
Codex is a first-class client too. When `codex` is on `PATH`, `install.sh` (or
`python3 ~/.claude/engram_codex.py install`) sets up four things:

- It registers the `engram-rust` MCP server, so Codex has `memory_recall`.
- It adds the same prompt recall hook, trusted through Codex itself.
- It sets MCP approval to `writes`, so read-only recall never prompts.
- It adds a usage block to `~/.codex/AGENTS.md`.

A Codex session resolves to the nearest store a tenant claims at or above its
directory, so `/root/work/api/src` recalls `-root-work-api`. It never falls into a
catch-all like `$HOME`. Recall is skipped for `codex exec` runs.

Set `harvest.codex.enabled: true` to also learn from interactive Codex sessions.
Check the wiring with `engram_codex.py status`; details are in
[CONFIG.md → Codex CLI](CONFIG.md#codex-cli).

### Automatic
A Stop hook harvests new facts each session; the daemon consolidates / fixates / syncs the graph (and the vector index, if enabled) on a cadence — all dry-run + human-approved.

### The console
`~/.claude/engram-tui.py` — a terminal UI over the whole store: dashboard (backend /
graph / vector health), memories (browse, search, view, edit, save, delete), recall,
vector search + re-sync, graph entity lookup, skills, and the staging/quarantine
queues. Pure stdlib `curses`, no server and no browser; saves and deletes go through
`save_memory.sh` / `delete_memory.sh`, the same gates the CLI uses.

## The 24/7 daemon
`engram-daemon` runs the pipeline + graph sync + health on independent cadences:
- **systemd** (GPU/host): a user timer fires `engram-daemon --once`.
- **container** (claude-only): `docker compose up` in `daemon/` runs the loop.

Its `graph` task runs the writer of whichever graph add-on is selected (the Rust sync for SQLite,
the Python writer in the add-on venv for graphiti).

## Safety & privacy
- **Local-first.** No account needed; memories live in `~/.claude/projects/<slug>/memory`. GitHub sync is opt-in (`--storage github`).
- **Dry-run by default.** Auto-graduate and skill-auto-install ship **off** — the pipeline prepares, a human approves mutations.
- **Injection guard.** Suspicious memories are quarantined out of recall (reversibly).
- **Embeddings never leave the machine.**

## Architecture
```
 transcript ──harvest──▶ .staging ──graduate──▶  .md store  ◀──curate/fixate──┐
 (Claude session)        (quarantine)            (SOURCE OF TRUTH, local)     │
        │                                            │  ▲                     │
        │                                     insert │  │ export (byte-exact) │
        ▼                                            ▼  │                     │
   recall (MCP) ◀──────── memory_recall ◀─── SQLite graph (triples) ───────────┘
        ▲                                     associative / temporal
        └──── memory_vector_recall ◀─── Qdrant vector index (OPTIONAL) ───────┘
                                        dense semantic search + fast dedup
        all LLM + embedding calls route through engram_llm:
           ollama (tiered)  |  claude (claude -p)   ·   embed: ollama nomic | fastembed (CPU)
        supervised 24/7 by engram-daemon (systemd timer OR docker compose)
```
> Both the graph and the vector index are **optional, rebuildable indexes** over the
> `.md` store. With neither (or with their services down), engram still runs on pure
> markdown. Add the vector index with `./install.sh --vector` (see [vector/README.md](vector/README.md)).

### The graph

The graph is a SQLite file, `~/.claude/index/graph.db`. The synchronizer records typed
triples with confidence, preserves replaced claims as history, and excludes quarantined
claims from recall. An install that still has the old Neo4j graph copies it once with
`engram-graph-to-sqlite`, which is read-only on Neo4j and checks that every count matches
before it reports success; then set `addons.graph: sqlite` (the default). `engram-app addons list`
shows which graph add-on this build contains and which one the config selects; see
[CONFIG.md](CONFIG.md#the-graph).

An install that still has a 1.4 **native** Neo4j graph can keep it where it is: select the opt-in
**neo4j add-on** (`addons.graph: neo4j`; `graph.backend: native` is the same), which reads that
graph as it is.

An install that already has a **Graphiti** graph has two choices. To leave Graphiti, copy it with
`engram-graph-copy --from graphiti --to sqlite --slug <store>` (store-driven: only memories whose
file is byte-identical to what Graphiti ingested are copied, with their facts; the rest is listed
and left for the native sync). `engram-graph-to-sqlite` handles only native `Engram*` graphs and
refuses a Graphiti one. To keep it, select the opt-in **graphiti add-on** (`addons.graph: graphiti`, built with the `graphiti`
Cargo feature, which `install.sh` turns on for you). Neo4j stays the store; Rust reads it for the
prompt hook, a Python child in the add-on venv serves full recall, and the daemon runs the Python
writer (plus its `reconcile` report, and an `export` report that is off unless you set `daemon.graphiti_export: true`: it writes a verbatim git-versioned copy of the memories under `~/.claude/graph/export/`). Graphiti recall fails closed and keeps its own
ordering instead of fusing with the keyword and vector legs. Atlas, the one-store API and the TUI read the graph through `engram-graph-query`, so their graph views work on such a box too. Details, limits and the install steps are in
[CONFIG.md](CONFIG.md#the-graphiti-add-on) and [ARCHITECTURE.md](ARCHITECTURE.md#4a-bis-the-graphiti-add-on-cargo-feature-graphiti).

See **[ARCHITECTURE.md](ARCHITECTURE.md)** for the full data flow and **[CONFIG.md](CONFIG.md)** for `engram.yaml`.

## Requirements
- `cargo` is required for the Rust API, hook, MCP, and indexer. `python3`, `jq`, `git`/`gh` remain required for the legacy lifecycle pipeline and optional sync.
- Vector index (optional): Docker (Qdrant) + a Python venv (qdrant-client, mcp, fastembed) — `./install.sh --vector` builds it. Or no Docker at all: `addons.vector: sqlite` keeps the index in a local SQLite file (`./install.sh --vector --vector-addon sqlite`; see CONFIG.md, "Vector add-ons").
- A backend: a reachable Ollama, **or** the `claude` CLI + an Anthropic API key.

## Status
Early but functional: the engine, commands, installer, graph, and daemon are
built and tested. Issues and PRs welcome.

## License
Apache-2.0.
