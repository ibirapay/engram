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
outside it. The pin is the value of the last `CLAUDE_MEMORY_SLUG=` assignment (an empty value is no
pin); bare exports, other names and comments never change it. `install.sh` only ever writes
comment/blank lines it preserves and one `export CLAUDE_MEMORY_REPO=<word>` assignment, so it stays
inside the grammar (`--repo` is limited to letters, digits and `. _ / : @ + -` for that reason).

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

## Vector store (Qdrant) — optional
A semantic index over the `.md` store for dense recall + fast (ANN) dedup. **Off by
default**; with it disabled or Qdrant unreachable, engram falls back to pure markdown.
Enable with `./install.sh --vector` (which also flips `enabled: true` and registers the
`engram-vector` MCP server). Embeddings reuse `engram_llm.embed()` (768-dim), so the
vector space matches the graph.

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

## Hybrid recall (Reciprocal Rank Fusion)
`memory_recall` / `memory_recall_hybrid` (on `engram-rust`) fuse graph + vector +
keyword (BM25) into one ranking keyed by the memory filename, embedding the query
once; they degrade to vector+keyword on no-graph installs. `engram-graph` and
`engram-vector` no longer expose recall tools (they re-embedded the query, so a
recall through one plus `engram-rust` hit the embedding model twice). Each ranker
degrades independently.

## The graph

```yaml
addons:
  graph: sqlite                  # sqlite (built in) | neo4j | graphiti (not built in)
```

The graph is a SQLite file, `~/.claude/index/graph.db` (override with `ENGRAM_GRAPH_DB`),
read by the recall hook and the `engram-rust` MCP server and written by
`engram-native-graph-sync`. Native node identity includes the memory store slug and every
row carries the tenant. A config with no `addons:` block and no `graph.backend` uses it,
and a fresh install's `engram.yaml` says `addons.graph: sqlite` explicitly.

### Add-ons

An add-on is an optional piece of an engram build, named in a fixed registry inside the
binary. Today the registry has the graph add-ons `sqlite`, `neo4j` and `graphiti`, and the
embed add-on `onnx` (the `engram-embed` server). Only `sqlite` and, when built with the
`embed-onnx` Cargo feature, `onnx` are built into this engram; `neo4j` and `graphiti` are
listed so the config and the hints can name them.

`engram-app addons list` prints the table (`--json` for scripts: `registry_version`, one row per add-on
with its `compiled` flag, capabilities and `selected`, and a `config` block, excerpted below). It reads
the config file and `ENGRAM_GRAPH_BACKEND`, needs no API token, binds nothing, and still
answers when the config is missing or invalid (the failure is part of the report). The
table output also says why a selected graph add-on would be refused; both outputs report a
`graph.backend` that `addons.graph` or the environment is overriding and any key under
`addons:` this build does not use.

```json
"config": { "loaded": true, "graph": { "addon": "sqlite", "raw": "sqlite",
            "source": "addons", "ignored_graph_backend": null }, "unknown_keys": [] }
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
- `neo4j` or `native` from `addons.graph`: copy it once with `engram-graph-to-sqlite`, then set
  `addons.graph: sqlite`.
- `graphiti` or `graphiti_compat`, from any source: the graphiti add-on is not built into
  this engram, the existing Graphiti graph is not read, written or changed, `addons.graph:
  sqlite` switches to the built-in SQLite graph (which starts empty), and keeping Graphiti
  needs an engram build that includes the graphiti add-on. These hints never recommend
  `engram-graph-to-sqlite`: it copies only native `Engram*` Neo4j graphs, so on a Graphiti graph
  it would produce an empty copy.
- From `ENGRAM_GRAPH_BACKEND` (which beats `addons.graph`, so naming a config key would not
  help): every hint says to unset `ENGRAM_GRAPH_BACKEND` or set it to `sqlite`.

To move an old Neo4j graph across, run `engram-graph-to-sqlite` (read-only on Neo4j; it fails
unless memories, facts, embedded facts and triples all match) and set `addons.graph: sqlite`
(or `graph.backend: sqlite`, the same thing). The `neo4j_*` keys are read only by that
command.

The Atlas and `engram-app` config editors show the selected value as written (the
environment is not part of it: they edit the file) and save it where the file keeps it: into
`addons.graph` when the file already has that key, otherwise into `graph.backend` (a save
never creates an `addons:` block). They still refuse to save anything but `sqlite`.
`install.sh` warns about a legacy selection in an existing `engram.yaml` with the same
wording; it ignores `ENGRAM_GRAPH_BACKEND`, which belongs to the services' environment, not
the installer's.

**The installer and the Rust build.** `install.sh` builds the Rust binaries before it places
any file, and a failed build stops the install with nothing changed (`ENGRAM_RUST_BUILD=best-effort`
warns and keeps the installed binaries; `skip` never runs cargo; a missing `cargo` is only a
warning). It builds with `--no-default-features`, so `engram-embed` (the `onnx` embed add-on) is
built and installed only with `--embed-onnx` / `ENGRAM_EMBED_ONNX=yes`, or when
`~/.claude/rust/engram-embed` is already installed; `--no-embed-onnx` forces it off. Nothing in
`engram.yaml` selects it: `embed.provider: fastembed` embeds in-process in Python. The
`embed-onnx` feature needs a prebuilt onnxruntime that wants glibc 2.38 (EL9 has 2.34), so build
with `cargo build -p engram-app --bins --no-default-features` on such a box.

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
    timeout_ms: 2500             # per-leg HTTP budget
```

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

## Graph file
`~/.claude/index/graph.db` holds the graph (see above). `ENGRAM_GRAPH_DB` points the readers
and the writer at another file. There is no graph service to start and no password.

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
| SQLite graph | A `tenant` and a `slug` column on every table, and in every query. |
| Markdown store | A slug belongs to exactly one tenant. An explicit `--slug` naming another identity's store is refused, not filtered — the store is read straight off disk, where no database filter would help. |
| Vault | Every path is canonicalized and verified to resolve inside the tenant's vault, so a symlink pointing at another vault is refused. Agent writes are confined again, to `agent_subtree`. |
| MCP | `slug` is a tool argument and is validated per call. `tenant` is deliberately **not** a tool argument — it is fixed when the client launches the server, so a model cannot choose its own identity. |

### Migrating existing stores

Moving stores into tenants is not a config-only change: the Qdrant points must be
reindexed into the per-tenant collection (`engram-index`), and the graph re-synced under the
new tenant (`engram-native-graph-sync`). A slug claimed by two tenants fails config
validation, because that is exactly the leak the model exists to prevent.

## The wiki corpus (Obsidian vaults)

A tenant's `vault:` points at an Obsidian vault, indexed **read-only** apart from
one agent-writable subtree. It is a separate corpus from memories: its own Qdrant
collection, its own payload shape, its own MCP tools.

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

### Tools

| tool | purpose |
|---|---|
| `wiki_search(q, k)` | matching sections, with breadcrumb, path and score |
| `wiki_fetch(path, heading?, max_chars?)` | whole document or one section, budgeted |
| `wiki_write(path, content, mode?)` | file a note — agent subtree only |

`wiki_fetch` is what makes the feature useful: search finds the section, fetch
returns the surrounding document. A truncated fragment is what the memory path
already gives for a long document.

### Agent writes

Only under `<vault>/<agent_subtree>` (default `_agent/`). Four independent guards:

1. **Containment** — must resolve inside the vault, symlinks and `..` included.
2. **Subtree** — and inside the agent subtree, so curated pages cannot be touched.
   Separate from (1) deliberately: a change to one must not widen the other.
3. **Markdown only** — a sync client propagates whatever is in the vault.
4. **Redaction before the write**, not merely before indexing. A credential in a
   synced vault has left the box whatever the index holds.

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
so a restore stands the system back up. The Qdrant index and the SQLite graph are **not**
backed up: they are rebuildable from the `.md` store (`--rebuild`, and a graph sync that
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


## SilverBullet (browser editor over the vaults)

The vaults are server-side markdown; [SilverBullet](https://silverbullet.md) lets
you edit them from any browser on the tailnet without a sync layer, because it is
server-first — it serves the directory directly. engram keeps indexing the same
files; SilverBullet is just the human's editor. `./install.sh --silverbullet`
stands it up; `silverbullet/README.md` is the full guide.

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
