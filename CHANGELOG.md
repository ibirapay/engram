# Changelog

## 2.1.0 — three new add-on kinds, an embedded vector store, recall fixes

**In short:** 2.1 adds a reranker, recall telemetry, an embedded SQLite vector store and an
off-box git sync of the memory stores, each as an opt-in add-on, plus recall and dashboard
fixes. Every new behaviour is off by default: a 2.0 config loads unchanged and recalls exactly
as before. New registry kinds `rerank`, `observe` and `sync`, and a second `vector` add-on,
are appended after the 2.0 rows.

- **Reranker (`rerank/llama_cpp`).** `addons.rerank: llama_cpp` re-scores the top fused recall
  candidates with a cross-encoder (`llama-server --reranking`, or any Jina/Cohere-style
  `/v1/rerank` server) and reorders them; `rerank.min_score` can drop weak ones. Pipeline: fuse →
  rerank the top `rerank.candidates` → min_score → the hook's cosine floor → take `k`. A timeout,
  HTTP error or malformed reply falls back to the fused order and says why in `legs.rerank`; in
  the hook the call keeps 300 ms of the prompt budget for what follows it. Results gain
  `rerank_score`; the shadow floor log records each candidate's score. New `rerank:` block (url,
  model, api_key, candidates, timeout_ms, min_score, doc_chars). `tests/recall_eval/rerank_sim.py`
  simulates the pipeline offline. Not yet measured against a real reranker.
- **Recall health (`observe/log`, `observe/prometheus`).** `addons.observe: [log, prometheus]`.
  `log` appends one content-free JSON line per recall (hook, MCP, API) to
  `logs/observe/recall.jsonl`: per-leg status, latency and hits, floor verdicts, injected counts;
  never the prompt or any memory text. `prometheus` serves `GET /metrics` on `engram-app` (same
  bearer token), derived from that log. Atlas gains a **Recall health** page
  (`GET /api/atlas/recall-health`): per-leg p50/p95, timeout and error rates, the share of unknown
  floor decisions, recalls per hour, the commonest failure.
- **Embedded vector store (`vector/sqlite`).** `addons.vector: qdrant | sqlite` (default `qdrant`).
  The SQLite store needs no Qdrant, venv, container or MCP server: one WAL file per tenant and
  corpus under `index/vector-<collection>.db`, brute-force cosine (~5 ms for 1 000 × 1 024-dim
  vectors). `engram-vector` gains the `MemoryVectors` / `WikiVectors` traits with Qdrant and SQLite
  behind one holder; searches run off the async runtime in one read snapshot. Switching is a
  re-index (`engram-index --rebuild`, `engram-wiki-index --rebuild`). The Python vector tooling
  and auto-curate are Qdrant-only and say so. Installer: `--vector-addon sqlite` on fresh installs.
- **Store sync (`sync/git`).** `addons.sync: git` plus a `sync:` block: the daemon's `sync` task
  (daily) commits every owned store to a git remote you own. `engram_sync.py push | status |
  restore`. Files the secret scanner flags are refused (path and line, never the value), and the
  staged blobs are scanned again before every commit; history is never rewritten (a moved remote
  stops the run); URL userinfo is never printed or stored. The remote is not trusted: a tree with
  symlinks or submodules is refused before checkout, sources and destinations are read and written
  without following links, a symlinked store is read only as an alias of the same tenant's store,
  and `restore` writes only what `push` could have written (non-hidden `.md`). `restore` writes
  into an empty directory, or into the live store only when it is empty or after an
  `engram_backup` backup.
- **Recall.** `recall.vector.max_query_chars` caps the text sent to the embedder (hook and full
  recall), so a long prompt no longer misses the hook's vector deadline on a slow embedder; the
  keyword leg keeps the whole prompt. Default 0 (no cap).
- **Wiki.** `recall.wiki_max_chunks_per_page` limits chunks per page in `wiki_search`, backfilled
  to `k`; `vector_store.recall.wiki_threshold` sets a score floor for wiki chunks (Qdrant
  `score_threshold`, and the same floor in the SQLite store). Both off by default.
- **Graphiti.** `recall.graphiti_file_rank: best` orders files by their best edge rank instead
  of fact count (default `count`).
- **Add-ons page and registry.** An embed row per `embed.provider` (`llama_cpp`, `ollama`,
  `fastembed`) with `selected` following the config. Agent rows report `connected` and `wiring`
  (read-only, from each client's config files; no value is read out). Atlas's Tenants page lists
  memory stores no tenant owns (`GET /api/atlas/unassigned-stores`).
- **Tests.** The hook and rerank end-to-end tests run on tmpfs when there is one (SQLite fsync
  stalls on a busy disk-backed `/tmp` outlasted the keyword deadline). Matrix at release:
  470 / 516 (graphiti) / 493 (neo4j) / 539 (both) passed, 0 failed; Python 79 passed.

## 2.0.0 — a modular core with add-ons

Built on upstream 1.9.2, with this fork's local carries merged in.

**In short: 2.0 is a modular core with add-ons.** What 1.5.0 and 1.6.0 removed (the Neo4j
native backend, Graphiti and its tools) and what 53fada3 switched off (the wiki MCP tools)
are back as **opt-in add-ons**, each behind its own switch and, for code with dependencies, its
own Cargo feature: `addons.graph: sqlite` (the default, unchanged) `| neo4j | graphiti`, and
`addons.wiki: auto | true | false`. A default build and a default install are the 1.9.2 ones
plus the registry (`engram-app addons list`), the Python seam (`engram-graph-query`) and the
copy tool (`engram-graph-copy`). The entries below are grouped by series.

- **Add-ons: a registry, `addons.graph`, and `engram-app addons list`.** An add-on is an optional
  piece of an engram build, named in one const table (new crate `engram-addons`: graph `sqlite`,
  `neo4j`, `graphiti`; embed `onnx`). Nothing changes for a SQLite install; the graph add-on is
  now chosen in one place:
  - **`addons.graph`** selects it: `sqlite` (built in, the default), `neo4j` or `graphiti` (not
    built into a default build; each is built with its own Cargo feature, see the graphiti and
    neo4j entries below). Precedence is
    `ENGRAM_GRAPH_BACKEND`, then `addons.graph`, then `graph.backend`, then `sqlite`, resolved by
    `Config::graph_selection` in Rust and by `bin/engram_addons.py` in the daemon and Atlas; a
    shared fixture (`tests/fixtures/addon_aliases.json`) keeps the two equal. `native` and
    `graphiti_compat` are accepted everywhere as the old spellings of `neo4j` and `graphiti`.
  - **Config compatibility.** `graph.backend` keeps its exact 1.9.2 values (`sqlite`, `native`,
    `graphiti_compat`; anything else is still a load error), so a config written by this version
    still loads on 1.9.x. `addons.graph` is never a load error (an unknown name loads and is
    refused when the graph is opened; only a non-string value fails), and unknown keys under
    `addons:` load and are reported. An engram 1.9.x ignores `addons:`; set both keys while a
    box runs mixed versions.
  - **`GraphClient::connect(config, config_path)`** turns the selection into a backend; recall
    and `engram-native-graph-sync` no longer resolve the backend themselves. The graph is three
    traits (`GraphRead`, `GraphWrite`, `WriterStatus`) that `SqliteGraph` implements, behind the
    same `GraphClient`. `GraphClient::sqlite_graph()`, `native_memory_files` and `native_files`
    (no callers) are gone.
  - **`engram-app addons list [--json]`** prints what this binary was built with and which add-on
    the config selects, plus a warning for a `graph.backend` that `addons.graph` or the
    environment overrides and for each unknown key under `addons:`. It needs no API token and
    answers when the config is missing or invalid.
  - **The daemon and Atlas honour `addons.graph`.** The daemon's `graph_backend()` reads it; the
    Atlas and `engram-app` editors show the selection as written and save it where the file keeps
    it (`addons.graph` when the file has that key, else `graph.backend`).
  - **Refusal hints are source-aware (deliberate change of wording).** A graph add-on that is not
    built in still loads, switches the graph leg off with a hint, makes the sync exit non-zero and
    makes the daemon's graph job skip. The hint now depends on the value and where it was set:
    `graph.backend: native` keeps the 1.5.0 text byte for byte; `neo4j` / `native` from
    `addons.graph` says to copy it once with `engram-graph-to-sqlite` and set `addons.graph:
    sqlite`; `graphiti` / `graphiti_compat` from any source says the graphiti add-on is not built
    into this engram, that the Graphiti graph is not read, written or changed, and how to use the
    (empty) SQLite graph instead. It never recommends `engram-graph-to-sqlite`, which copies only
    native `Engram*` graphs and would leave an empty copy of a Graphiti graph. From
    `ENGRAM_GRAPH_BACKEND`, which beats `addons.graph`, every hint says to unset the variable or
    set it to `sqlite`, never a config key it would override. The old text was one message for all
    values (`graph.backend: graphiti_compat was removed in 1.5.0. Copy the graph once with ...`),
    which sent a Graphiti operator to a tool that cannot help. An unknown `ENGRAM_GRAPH_BACKEND`
    value now reads `unknown graph add-on '<x>' (known: sqlite, neo4j, graphiti)`.
  - **`engram.yaml.example` selects sqlite.** A fresh install used to be written with
    `graph.backend: graphiti_compat` (and a comment calling it the default), which made its graph
    leg refuse and would have selected a Graphiti add-on the day one is built in. It now ships
    `addons:\n  graph: sqlite`, with the add-on and precedence rules in comments, and no
    `graph.backend`. An existing `engram.yaml` is never rewritten; `install.sh` will list
    `addons` once among the new keys to compare. A config that still selects `graphiti_compat`
    keeps refusing the graph leg exactly as before.
  - Docs: CONFIG.md "The graph" (selection, aliases, hints, the editor rule), ARCHITECTURE.md
    section 4a. Tests: `crates/engram-addons`, `crates/engram-config`, `crates/engram-graph`,
    `crates/engram-hybrid`, `crates/engram-app/tests/addons_list.rs`, `tests/test_addons_config.py`.
- **The graphiti add-on (Cargo feature `graphiti`, off by default; `addons.graph: graphiti`).**
  The Graphiti knowledge graph in Neo4j, which 1.6.0 removed, is selectable again as an add-on:
  Rust reads it, the 1.x Python stack writes it. A default build and a SQLite install are unchanged
  (the feature adds no dependency; `cargo tree` is identical with it on). Build it with
  `cargo build -p engram-app --bins --no-default-features --features graphiti`, or let `install.sh`
  do it.
  - **Python stack restored.** `graph/` (`graph_sync.py`, `graph_maint.py`, `mg_config.py`,
    `mg_state.py`, `memory_graph_insert.py`, `memory_graph_recall.py`, `mg_mcp_server.py`,
    `memory_graph_export.py`, `memory_graph_reconcile.py`, `extract_spec.md`, `docker-compose.yml`)
    comes back byte-identical from the deployed line (tag `pre-2.0-local`), with its tests. Adapted
    afterwards, not rewritten: `graph/requirements.txt` pins the versions the deployed venv runs
    (`graphiti-core==0.29.2`, `neo4j==6.2.0`, `mcp[cli]==1.27.2`, `fastembed==0.8.0`, `pyyaml==6.0.3`);
    `graph_sync.py` runs its children only in the add-on venv (`ENGRAM_GRAPH_PYTHON`, else
    `graph/venv/bin/python`; a missing interpreter is exit 2, and the old `sys.executable` fallback is
    gone); `memory_graph_recall.py` echoes `"contract": 1`; and `mg_mcp_server.py` resolves its tenant from
    the session's store when `ENGRAM_TENANT` is unset (it used to raise `--tenant is required`).
  - **Read side in Rust.** `GraphitiGraph` (`engram-graph`) implements facts, stats, neighbours and
    writer status (`insert_state.json` / `sync_state.json`) over `CypherHttp`, now the one
    Cypher-over-HTTP transport (the Neo4j copy tool is rebuilt on it and behaves as before). Statements
    are scoped by `group_id` (the tenant), never by slug, and skip edges with `invalid_at` or
    `expired_at`. `SyncedFile` gains an optional `content_sha256` (absent from SQLite's JSON).
    `GraphClient` gets a Graphiti backend; its write methods answer `Unsupported`; `open_addon` and
    the now-public `connect_selected` take the config.
  - **Recall.** Full recall with graphiti selected disables the keyword and vector legs, returns
    Graphiti's own order (no RRF) from the Python child and **fails closed** when the child fails
    (`Graphiti recall is unavailable: ...`). The child must run in the add-on venv (no `python3`
    fallback) and its reply must carry `"contract": 1`: a bare array or a missing field is refused
    (a 1.x script with a 2.0 binary fails closed; a new script with an old binary works). The prompt
    hook reads Neo4j natively. **Behaviour change from the deployed 1.x hook:** it now takes up to 32
    query tokens after the stopword filter (it took the first 6), skips edges with `invalid_at` /
    `expired_at` (it returned them), and, on a config with no `tenants:`, serves facts only to the
    pinned store (`fast: the graphiti add-on scopes by tenant only; untenanted, its facts serve only
    the pinned store`), because the legacy graph is one group built from that store. The Neo4j
    request carries a deadline (`recall.timeout_ms`, at least 250 ms) and a 3 s connect timeout.
    `RecallEnv` is the seam that lets the mode be tested end to end without touching the environment.
  - **Registry.** The graphiti row now lists `feature: graphiti`, the `neo4j` service
    (`graph.neo4j_uri`) and its install footprint (uv venv `graph/venv` pinned by
    `graph/requirements.txt`, `graph/docker-compose.yml`) in every build, and its capabilities
    (`scope:tenant`, `fact_lookup`, `writer_status`, `stats`, `neighbors`, `fact_search`,
    `entity_resolution`, `multi_hop`, `temporal`) only when the binary has it. This replaces the
    phase-2 rule that an unbuilt row advertises no feature. `entity_resolution` merges within one
    store (one group can hold same-named nodes and reads return their union); `temporal` is read
    support only, the writer never sets `invalid_at`. `tests/fixtures/addon_aliases.json` pins the
    contract version and the footprint across Rust, the installer and the daemon. A
    `const` assertion in `engram-graph` and `engram-hybrid` fails the build if the feature chain is
    only partly enabled. The hint for a graphiti selection in a build without the feature keeps its
    text but ends "to keep Graphiti, rebuild with the `graphiti` feature (install.sh does this when
    addons.graph selects it)". `engram-native-graph-sync` refuses a graphiti selection before it
    reads a password or opens a connection, and names the Python writer.
  - **Daemon.** `task_graph` dispatches on `addons.graph`: graphiti runs `graph_sync.py --insert` per
    tenant and store in the add-on venv (then `graph_maint.py --refresh-changed --apply` and a second
    insert when edited memories are reported), with `--limit` `daemon.graph_sync_limit` or **25** when
    unset (a run killed while extracting commits nothing). A missing footprint or Neo4j down defers the
    task; it never falls back to `sys.executable` or the SQLite sync. The `export` (`--export --verify`)
    and `reconcile` tasks are restored for graphiti, once per tenant, and are a silent permanent skip
    under any other add-on. `export` is also opt-in (`daemon.graphiti_export: true`, default false):
    it writes a verbatim copy of every memory of the tenant's group plus a git commit per run under
    `~/.claude/graph/export/<tenant>/`, so it is a permanent stamped skip until enabled. Its
    `--verify` drift check compares the whole group with the union of all of the tenant's stores
    (it used to compare with the first store only, so sibling stores showed as missing). `health` reports `neo4j`. Stale `export` / `reconcile` keys in
    `daemon_state.json` are harmless.
  - **Installer.** `--graph-addon sqlite|neo4j|graphiti` (`ENGRAM_GRAPH_ADDON`) writes `addons.graph`
    into a **new** `engram.yaml` only; on an existing config that selects something else it exits 2
    and changes nothing, and `neo4j` on a fresh install exits 2 (nothing builds it yet). The installer
    asks the binary it just built which graph add-on is selected and whether it is compiled, and builds
    again with the row's feature when it is not; there is no add-on table in shell. Hard stops, all before
    a file is placed (relaxed to warnings by `ENGRAM_RUST_BUILD=best-effort`): still not built after the
    rebuild, unknown keys under `addons:`, an engram home other than `$HOME/.claude`, a venv without an
    executable interpreter, no venv and no `uv`, and a `graph/neo4j/data` with no `graph/.env`. The scripts
    are placed before the Rust binaries. The venv is built with `uv` only when absent; an existing one is
    never recreated, and one that fails the metadata probe gets `uv pip install -r` only. `.env` is
    generated only when both it and `neo4j/data` are absent. Neo4j starts through `docker compose`
    (`--no-start-services` skips it); the `engram-graph` MCP server is registered only when none is
    (`claude mcp` follows `CLAUDE_CONFIG_DIR`, and the installer now says so). The installer no longer
    removes a registered `engram-graph` entry unconditionally: it does so only for another known add-on,
    and touches nothing when the selection cannot be read. `warn_legacy_graph_backend` says "built into
    this engram" for a compiled graphiti, keeps its warning when it is not, and says it could not verify
    when no binary could be asked. `daemon.env` gains `ENGRAM_GRAPH` and `ENGRAM_GRAPH_PYTHON` under
    graphiti. `hermes_register` matches a whole server name (a substring match let `engram` hide behind
    an existing `engram-graph`).
  - **Not done here.** Atlas and `engram_api.py` still read `graph.db`, so their graph views are empty
    on a graphiti box (done in "The Python seam" below). `engram-graph-to-sqlite` is never advised for a
    Graphiti graph. The installer never edits an existing `engram.yaml`.
  - **CI and tests.** Matrix legs `graphiti` and `default + graphiti` (clippy, tests, no new
    dependency, a partly enabled feature must not compile, the row follows the feature); an opt-in
    workflow `graphiti-live.yml` runs the writer, recall, MCP tools and the Rust reads against a throwaway
    Neo4j service container (`ENGRAM_TEST_NEO4J_HTTP`; refuses ports 7474/7687 and a non-empty
    database). New tests: `crates/engram-graph` (fake Cypher endpoint), `crates/engram-hybrid`,
    `crates/engram-app`, `tests/test_daemon_graphiti.py`, `tests/test_graphiti_recall_contract.py`,
    `tests/test_graphiti_mcp_tools.py`, `tests/test_graph_sync_interpreter.py`,
    `tests/test_install_graph_addon.sh`, `tests/test_ci_graphiti_job.py`, the live tests, and the
    restored graph tests (`test_graph_sync_state.py` now resolves the modules from the checkout and skips
    only when a third-party package is missing). Docs: CONFIG.md "The graphiti add-on", ARCHITECTURE.md
    4a-bis, README.
- **The Python seam: Atlas, the one-store API and the TUI read the graph through `engram-graph-query`
  (every graph add-on, scoped by tenant and store).** They used to open `graph.db` with their own SQL.
  None of it filtered by tenant (`engram_api.py` counted the whole file, Atlas filtered by slug only, the
  TUI not at all), and on a graphiti box all of it was empty. They now run one Rust binary through one
  stdlib helper, so there is a single implementation of the scoped reads. Design and the contract:
  ARCHITECTURE.md 4a-ter; behaviour and operator notes: CONFIG.md "Graph views: Atlas, the API and the
  TUI" and "Add-ons".
  - **`engram-graph-query`** (shipped by every build, installed with the other binaries): `stats`,
    `neighbors`, `synced-files` and `evidence` for stores the caller names with a repeatable
    `--slug=<s>`, each read as the tenant that owns it, as one JSON document with `contract: 1`
    (`tests/fixtures/graph_query_docs.json` pins it on both sides). Exit 0 all rows ok; 2 unusable
    invocation; 3 the selected add-on cannot answer (a graphiti selection in a build without the feature
    is exit 3 with the not-built hint); 4 a row failed. `--tenant` is a cross-check only and has no
    `ENGRAM_TENANT` binding, so a multi-tenant call is never narrowed by the environment. `--timeout-ms`
    (default 10 000) bounds the whole call. A sqlite install with no `graph.db` answers empty and creates
    nothing.
  - **`GraphClient`** gains `stats`, `neighbors`, `synced_files`, `pending_count` and `evidence` for both
    add-ons, and `GraphRead::evidence` with the new capability `evidence` (graphiti now lists 10
    capabilities when built). Graphiti evidence reads the writer's done map and asks Neo4j with two
    statements per tenant, however many stores it owns, scoped by `group_id` and never by slug.
  - **`bin/engram_graph_query.py`** (stdlib, Python 3.9): finds the binary at `$ENGRAM_GRAPH_QUERY`, else
    `<ENGRAM_BIN or ~/.claude>/rust/engram-graph-query`, sets `ENGRAM_BIN` for the child when the parent
    has none, and turns every failure (no binary, a binary older than the helper, a crash, a timeout,
    non-JSON, a contract mismatch) into an explicit exception. Nothing falls back to reading `graph.db`.
  - **`/api/graph/stats` and `/api/graph/neighbors` are scoped (behaviour change).** The default is the
    active store, not the whole file; `?scope=all` sums every store on disk and answers 503 rather than a
    partial sum when any store cannot be asked. On graphiti the default is the tenant's whole group
    (`scope.granularity: tenant`, live facts only) and neighbours are live edges of that group, at most
    50. `/api/health` reports the selected add-on under `graph` and has no `neo4j` key.
  - **Atlas shows per-store coverage for every store a tenant owns**, not the one store `engram.env`
    pins (`_graph_project` and its `-root` fallback are gone, so an installed `engram_tenant.py` without
    `pinned_slug` no longer matters). Stores no tenant owns are `unknown` with no warning. A new
    `incomplete` status marks a memory the graph records but does not hold, and **a sqlite memory row
    without its sync marker is now `incomplete`, where it was `stale`**, so `stale` means edited since the
    sync on both pages. Stale is live for every store (sha256 against the per-store writer state);
    where nothing is recorded it is `stale_unmeasured`, never stale. Shared-entity edges stay inside one
    store. Pending makes one `synced-files` call per 15 s. A graph that cannot be asked is a warning and
    `unknown`/unmeasured, never zero. The System card reads `Graph · <add-on>` from `?scope=all`; its
    numbers on a graphiti box are per-tenant live-fact totals, not the old whole-database card.
  - **Atlas has an Add-ons page.** `GET /api/atlas/addons` passes through the installed
    `engram-app addons list --json` (cached 30 s): every registered add-on grouped by kind, whether this
    build includes it, whether `engram.yaml` selects it, and its contract version, Cargo feature,
    aliases, services, install footprint and capabilities. Read-only; a missing or pre-registry binary
    is a warning on the page, not an error.
  - **The TUI** reads the active store through the helper with a 3 s budget (`N memories, E entities, F
    facts (<addon> graph[, tenant-wide])`) and exits with instructions, instead of a traceback, when an
    installed `engram_tenant.py` predates `pinned_slug` and `engram.env` pins a store.
  - **The config editors can switch the graph add-on.** The Rust editor and Atlas list the add-ons; an
    unchanged selection saves and writes no graph key (so every other field saves on a graphiti box); a
    change needs `confirm_graph_switch` naming the target, checked server-side, and writes only the key in
    use (`addons.graph` canonical, or `graph.backend` in its legacy spelling, kept equal when both exist;
    `addons.graph` is never created). `neo4j` is refused until it has a feature; `graphiti` on a build
    without the feature is accepted with a warning that it takes effect after `install.sh` rebuilds. The
    Python fallback (Rust API down) saves an unchanged selection only. Add-on names in an edit are
    case-sensitive (`SQLite` is refused as unknown; the editor no longer lowercases `graph.backend`), so
    an unchanged unknown value sent back as shown still compares equal. Restart `engram-api` after an
    install: a running pre-2.0 API accepts a change with no confirmation.
  - **`engram.env` refuses assignments to shell-reserved variables** (`UID`, `EUID`, `PPID`,
    `SHELLOPTS`, `BASHOPTS`, `BASH_VERSINFO`, `POSIXLY_CORRECT`) in Python and Rust, so the file is
    unsupported like any other out-of-grammar one; the first six abort a `set -e` shell that sources
    it and the last switches it to POSIX mode. A bare `export UID` stays supported. `install.sh` checks
    an existing `engram.env` before it places any file and exits 1 naming the line.
  - **Installer.** `engram-graph-query` joins the installed binaries. `install.sh` now warns (and
    changes nothing) when an `engram-*.service` unit runs an `atlas_api.py` outside this checkout's
    `atlas/`, or this checkout has no `atlas/dist/index.html`: Atlas serves only its own checkout's
    bundle and nothing builds, places or restarts it.
  - **Deviations (from the plan and from earlier designs).** No stdlib `sqlite3` fast path (a spawn
    is about 11 ms; a second copy of the scoped SQL is what the unscoped reads were). `--slug` is
    repeatable instead of one scope per call, and each slug resolves to its owning tenant. A missing
    SQLite graph answers empty instead of an error. Unlike the other eight binaries, `--tenant` has no
    `ENGRAM_TENANT` binding. Phase-2 section 1.6 ("Atlas must not spawn a process per request"): Atlas
    still resolves the selection with the pure functions, but its graph reads spawn the binary, once per
    snapshot cache miss and at most once per 15 s for Pending. Phase-2 section 9 ("editors accept all
    three add-ons"): neo4j is refused until phase 7 gives its row a feature. Not added: a
    `pending-count` verb, an `info` verb, an HTTP route for add-ons, a `neo4j` key in `/api/health`.
    Also: Pending gains per-store `graph_known`, `graph_unknown_stores` in the totals and each tenant
    rollup, and `stale_unmeasured`; the Python fallback shows canonical add-on names; the installer's
    `engram.env` check embeds a short Python call to `engram_tenant.parse_env_pin`.
  - **Known limits.** A synchronous SQLite call cannot be interrupted by the budget: the 5 s busy
    timeout and the helper's subprocess timeout bound it. Graphiti evidence scans the group's live
    edges once per tenant, a cost not measured on a large graph; a graph too big for the budget
    degrades to `unknown` plus a warning. An open browser tab keeps the old bundle until reloaded. The
    UI service must be able to execute `rust/engram-graph-query` (SELinux labels were not checked).
    A guarded `import engram_graph_query` in the TUI can pick up a checkout's helper when run from a
    checkout.
  - **Tests.** `tests/test_graph_query_helper.py`, `tests/test_graph_query_cli.sh`,
    `tests/test_api_graph_scope.py`, `tests/test_atlas_graph_coverage.py`, `tests/test_tui_graph.py`,
    `tests/test_addons_config.py`, `tests/test_engram_env_pin_readers.py`,
    `tests/test_engram_env_pins.py`, `tests/test_install_env_reserved.sh`,
    `tests/test_install_rust_build.sh`, `crates/engram-app/tests/graph_query_cli.rs` and the new
    `engram-graph`, `engram-addons` and `engram-app` unit tests.
- **The neo4j add-on (Cargo feature `neo4j`, off by default; `addons.graph: neo4j`, or the 1.4
  `graph.backend: native`).** 1.5.0 removed the Neo4j native backend; it is back as an opt-in
  add-on for a graph several hosts share. A default build is unchanged (no new dependency: the
  transport is the HTTP client every build has; CI diffs the dependency tree).
  - **`Neo4jGraph`** (`engram-graph/src/neo4j_native.rs`) implements `GraphRead`, `GraphWrite` and
    `WriterStatus` over the 1.4 model (`EngramMemory` / `EngramFact` / `EngramTriple`, the same
    property names, so a 1.4 graph reads as it is and its commit markers count). Not written any
    more: `EngramEntity` and its edges (no query read them). A retired fact or triple is deleted
    rather than orphaned. Every statement binds `$tenant` and `$slug` (a test checks it). Each
    write is one transaction (`CypherHttp::transaction`, several statements in one request).
  - **Recall is identical to sqlite by construction.** The ranking moved out of `sqlite.rs` into
    `rank.rs` (no behaviour change for sqlite; its tests are unchanged), and both backends only
    fetch candidate rows. `engram-graph/tests/conformance.rs` runs 17 scenarios on each backend,
    a differential test (one generated store written to both, 231 reads compared) and a
    read of a graph shaped the way 1.4 wrote it (orphans, `legacy_name`, datetime timestamps).
    Its Neo4j leg runs against a server named by `ENGRAM_TEST_NEO4J_HTTP` and refuses the
    loopback ports 7474/7687 (the guard `graphiti_live.rs` had, now shared in
    `tests/common/live_guard.rs`). Allowed differences: none in what recall returns; the order of
    the facts inside one keyword or semantic hit is not contractual on either backend.
  - **Registry.** The neo4j row names `feature: neo4j`, the `neo4j` service
    (`graph.neo4j_uri`) and, when built, SQLite's eight capabilities. A const assertion pins the
    row to the feature, as for graphiti.
  - **Hints (wording change).** Without the feature, `addons.graph: neo4j|native` and
    `ENGRAM_GRAPH_BACKEND=neo4j|native` now say "to keep it, rebuild with the `neo4j` feature
    (install.sh builds it when neo4j is selected), or copy it once with `engram-graph-to-sqlite`,
    then ..." (Rust, `engram_addons.py` and `install.sh` alike). `graph.backend: native` keeps the
    1.5.0 text byte for byte (R-HINT). With the feature there is no hint.
  - **Writer and daemon.** `engram-native-graph-sync` writes it unchanged. The daemon's graph task
    runs that sync for neo4j as for sqlite instead of refusing in Python; a binary without the
    feature refuses with the hint and the task fails.
  - **Installer.** The registry row is what the preflight reads, so a neo4j selection is built again
    with `--features neo4j`, like graphiti. `./install.sh --graph-addon neo4j` on a fresh box now
    installs (it exited 2 before). Nothing of the graphiti footprint is touched (no venv, uv, compose
    or `engram-graph` MCP server; an existing `engram-graph` entry is retired as for sqlite). The
    server is the operator's: the installer starts none.
  - **Editors.** neo4j is a switch like graphiti (with the rebuild warning on a build without it),
    no longer refused. The "no feature" refusal stays in the code for a future row.
  - **MCP.** `memory_recall` says "the Neo4j graph" on a neo4j install; nothing else in the list
    changes.
  - **CI.** Matrix legs `neo4j` and `every graph add-on`; on the `neo4j` leg a partly enabled feature
    must not compile and the feature must not change the dependency tree. A new opt-in workflow,
    `neo4j-live.yml`, runs the conformance suite against a Neo4j service and fails if a Neo4j test
    skipped.
  - **Not here.** A Graphiti graph is not read by this add-on (no `Engram*` nodes); that is the
    graphiti add-on. Copying between graphs is `engram-graph-copy` (next entry).

- **`engram-graph-copy`: copy one store's graph between add-ons, verified, never writing the
  source.** `--from graphiti|neo4j|sqlite --to neo4j|sqlite --slug S` (new binary, installed with
  the others; writing to Neo4j needs the `neo4j` feature).
  - **Verified by manifest.** Four counts plus a SHA-256 over every row, sorted, are computed on
    what was read and on the destination read back; any difference fails. The destination's scope is
    replaced (one SQLite transaction, one Neo4j request). Refused: a missing `--slug`, a slug of
    another tenant, the same graph at both ends (Neo4j to Neo4j, or one SQLite file), an empty
    source without `--allow-empty`, a missing source file (opened read-only, never created), and a
    native read of a scope that is really a Graphiti graph.
  - **From Graphiti, store-driven** (the 1.4 `--bootstrap-from-legacy` rules, moved into
    `engram_graph::copy` with `verified_episode`, `valid_wins` and `redacted_fact`): only files
    whose current bytes an episode of the tenant's group ingested, with that episode's facts; live
    beats superseded; everything redacted; edited and never-ingested files listed. Graphiti's
    embeddings only with `--keep-embeddings`; a memory is copied committed (the sync's own key,
    now one function, `engram_graph::copy::memory_sha`) only when every fact kept a vector.
    Entities, `LINKS_TO` and triples are not copied.
  - **New library surface.** `SqliteGraph::open_read_only` and `SqliteGraph::export`,
    `Neo4jGraph::import` (one transaction; `seq` follows the row order, so neighbour order
    survives), `copy::read_neo4j` (through the memory, ordered as `neighbors` answers, fact count
    checked), `copy::read_graphiti`, `CopySet::manifest`.
  - **`engram-graph-to-sqlite`** refuses a scope with no native memory whose group holds Graphiti
    episodes (it used to "succeed" with an empty copy) and names the `engram-graph-copy` command.
  - **Tests.** In the conformance suite: SQLite to SQLite (manifest and every read equal, a second
    copy replaces), the read-only source, sqlite to neo4j to sqlite (manifests equal at every hop,
    every read equal on all three), and a Graphiti fixture (byte-identical episode only,
    edited/never-ingested reported, live beats superseded, redaction, another group never read,
    committed only when complete, and the Graphiti nodes unchanged afterwards). The binary's own
    rules are tested over SQLite files (`crates/engram-app/tests/graph_copy_cli.rs`).

- **Registry descriptors for `vector`, `llm` and `agent`.** `engram-app addons list` now shows the
  whole build: `vector/qdrant`, `llm/ollama|llama_cpp|claude|ccg` and
  `agent/claude_code|codex|hermes|opencode` join the graph, embed and wiki rows (appended, so the
  existing rows keep their positions in `--json`). They are descriptors only (no trait, no Cargo
  feature, no capabilities, contract 0). `selected` is `true`/`false` on llm rows (the top-level
  `backend:`) and on the vector row (`vector_store.enabled`), `null` on agent rows. Nothing new
  is read under `addons:`.

- **`update.sh`: system units, `--branch`, `--stash`, and an interpreter preflight.** Units are
  found and restarted in the scope they live in (user or system, per unit), so a host that runs
  engram system-wide (`engram-daemon.service`, `engram-api.service`, an Atlas unit under any
  name that runs `atlas_api.py`) is updated as one that runs it per user; a system-wide
  `engram-daemon.service` counts as `--daemon systemd`. `--branch <name>` deploys a branch other
  than the default (it must be checked out). `--stash` stashes local edits on `--apply` instead
  of refusing, and leaves them stashed. A preflight checks every engram unit's `ExecStart`
  program (present; Python 3.10+; an Atlas interpreter that cannot import fastapi is warned
  about) and `--apply` refuses while one fails. `install.sh` is given the daemon unit's
  interpreter unless `ENGRAM_PYTHON` is set. The Atlas step no longer `pip install`s fastapi
  into the graph venv (a uv venv has no pip, and Atlas needs no venv). The probe now runs a hook
  command registered with arguments. `ENGRAM_SYSTEMCTL` replaces systemctl in tests.

- **`install.sh`: `ENGRAM_PYTHON` and a Python 3.10+ preflight.** Upstream's engine no longer
  runs on Python 3.9 (an f-string in `memory_distill_verified.py`), and the daemon unit was
  written with whatever `python3` came first on PATH. `ENGRAM_PYTHON` names the interpreter;
  it is checked (3.10 or newer) before anything is built or placed, every Python step of the
  installer runs on it, and the daemon unit's `ExecStart` is written with it.

- **CI: a minimal install in a container.** New job `minimal-install` runs the real
  `install.sh` in `rust:1-bookworm` (no Docker, Neo4j, Qdrant, uv, LLM or agent CLI) and
  `tests/ci_minimal_install.sh` checks that the core binaries are installed and nothing an
  add-on brings is (no engram-embed, engram-wiki-index, Graphiti venv/compose/.env, vector venv
  or SilverBullet file), that `addons list` reports sqlite selected and the wiki off, that
  `engram-recall` finds a memory and that `engram-mcp` lists the two core recall tools. The
  portability job's binary list includes `engram-graph-copy`.

- **`install.sh` builds the Rust binaries before it places any file, and a failed build stops
  the install.** It used to build after the engine was copied and only warn on failure, so a
  box whose build failed (for example the `engram-embed` link, below) kept every old Rust binary
  beside new Python files, and `update.sh` re-applied local overrides on top of that mix. Now the
  build is a preflight: on failure the installer prints the tail of the cargo output, exits 1 and
  has changed nothing on disk. `ENGRAM_RUST_BUILD=best-effort` restores the old tolerance (warn,
  keep the installed binaries, install the rest); `ENGRAM_RUST_BUILD=skip` never runs cargo
  (tests, emergencies). A missing `cargo` is still only a warning. The binaries are read from
  `CARGO_TARGET_DIR` when it is set (they used to be read from `<repo>/target` regardless).
- **`engram-embed` is installed only on request (behaviour change on a fresh install).** The
  installer builds with `--no-default-features` and adds the `embed-onnx` feature only for
  `--embed-onnx` / `ENGRAM_EMBED_ONNX=yes`, or when `~/.claude/rust/engram-embed` is already
  installed, so an upgrade keeps a server an operator may be running. `--no-embed-onnx` /
  `ENGRAM_EMBED_ONNX=no` forces it off. A stale `target/release/engram-embed` from an earlier
  default build is never installed, and an installed copy is never deleted. Nothing reads
  `engram.yaml` for this: `embed.provider: fastembed` embeds in-process in Python and never
  contacts `engram-embed`. The default `cargo build` still builds all ten binaries (CI and
  Ubuntu are unchanged); the point is that the prebuilt onnxruntime needs glibc 2.38, which
  EL9 (2.34) cannot link, and that one failure used to skip installing every Rust binary.
- **The installer's legacy graph-backend warning is split by value.** `graph.backend: native`
  (a Neo4j graph) still points at `engram-graph-to-sqlite`. `graphiti` / `graphiti_compat` now
  says the graphiti add-on is not built into this engram, that the Graphiti graph is not read,
  written or changed, and how to switch to the (empty) SQLite graph; it never recommends
  `engram-graph-to-sqlite`, which copies only native `Engram*` graphs and would leave an empty
  copy of a Graphiti graph. `addons.graph` is read first because it beats `graph.backend`.
  Test: `tests/test_install_rust_build.sh`.

- **Codex CLI as a first-class engram client.**
  - `bin/engram_codex.py install|status|uninstall` registers the `engram-rust` MCP
    server (own `ENGRAM_BIN`/`ENGRAM_CONFIG`; sets `default_tools_approval_mode = "writes"` in
    the Codex MCP registration),
    merges the prompt recall hook into `~/.codex/hooks.json`, writes an engram block into
    `~/.codex/AGENTS.md`, and trusts the hook through `codex app-server` (Codex skips
    untrusted hooks; `status` detects voided trust and `install` re-trusts). `install.sh`
    runs it when `codex` is on `PATH` (`--codex` / `--no-codex`).
  - `engram-mcp` and `engram-recall-hook` take `--nearest-store`: a session resolves to the
    deepest claimed store at or above its cwd, never adopting `$HOME` or single-component
    ancestors (`nearest_store_dir` in `engram-tenant` / `engram-paths`, mirrored in Python
    as `engram_tenant.nearest_store_slug`). `engram-mcp` marks `memory_recall` and
    `memory_recall_hybrid` `readOnlyHint`, so Codex's `writes` approval mode (set by
    `engram_codex.py`, not by `engram-mcp`) auto-approves recall.
  - `engram-recall-hook --interactive-only` stays silent for `codex exec`, subagent and
    guardian-review sessions.
  - `harvest.codex` (off by default): `memory_harvest.py --source codex` reads only
    interactive (`cli`/`vscode`) top-level rollouts, user and assistant messages only,
    staging each session into its own store.
  - One store rule on every Codex path: the `engram.env` pin is authoritative; with no pin, the
    nearest tenant-claimed store at or above the session's cwd (never `$HOME` or a
    single-component ancestor). Recall (`--nearest-store`), harvest/graduation and manual saves
    all follow it. Harvest reads the pin from the `engram.env` file (new shared helper
    `engram_tenant.pinned_slug()`, which the daemon's `memory_slug()` now uses too, precedence
    unchanged), routes every Codex session to it, and ignores a pin that is not a single path
    component with a warning; so a pinned install stages and graduates only the pin. The daemon
    and the Rust `resolve()` use env `CLAUDE_MEMORY_SLUG` > pin; `memory_lib.sh` keeps
    upstream's pin > env order.
  - The `engram.env` pin is parsed by a strict allow-list grammar for the whole file (blank,
    full-line comment, `[export [-- ]]NAME=VALUE [# comment]`, bare `export [-- ]NAME...`); any
    other line (heredoc, `if`/function/subshell, continuation, `&&`, `return`/`exit`, an open
    quote, ...) makes the file unsupported: no pin and one warning. Atlas and the TUI now read the
    pin through the same helper. Shared table: `tests/fixtures/engram_env_pins.json`; see
    CONFIG.md "engram.env grammar".
  - `ENGRAM_FORCE_SLUG`: for a caller that names its target store explicitly, `memory_lib.sh`
    lets it win over the `engram.env` pin. Must be a single path component (validated, refused
    otherwise). Used by the pipeline's Codex-store graduation loop (with `CLAUDE_MEMORY_SLUG`
    set to the same store). The `AGENTS.md` save command does not use it, so a pinned install's
    Codex saves land in the pin that recall reads. Test: `tests/test_force_slug.sh`,
    `tests/test_pipeline_codex_loop.sh`.
  - Tests: `tests/test_install_codex.sh`, `tests/test_harvest_codex.py`.
- **Log rotation.** A new daemon task, `logs`, rotates any `~/.claude/logs/*.log` larger
  than `logs.max_mb` (default 8) into gzipped `.N.gz` generations, keeping `logs.keep`
  (default 3). The task runs every 79200 s (22 h, like the other daily tasks;
  `daemon.intervals.logs`). Tests: `tests/test_daemon_upkeep.py`.
- **llama.cpp health check no longer generates.** With `backend: llama_cpp`, the health
  probe is `GET {base}/models` with the bearer `llama_cpp.api_key` instead of a chat completion,
  which on a single-session server evicted the cached conversation of whatever chat ran last.
  A configured `llama_cpp.model` that is not in the list is reported as a note in `detail`,
  while `generate` stays true (llama-server ignores the request's `model` field). For
  non-Ollama backends health reports the configured `model` instead of the Ollama-only `tier`
  (`bin/engram_llm.py`).
- **Staged candidates expire again with auto-graduation off.** `memory_stage_apply.py` expires
  candidates older than `auto_graduate.staging_ttl_days` into `.staging/.expired/` (recoverable)
  whenever the run has `--apply`, whatever `auto_graduate.enabled` says, so `.staging/` no longer
  grows forever on an install that never enabled graduation. Without `--apply` it only reports
  what it would expire. Graduation itself is still gated by `enabled`.
- **`install.sh` skips the per-user units on a system install.** When a system-level
  `engram-daemon.service` is enabled, the per-user `engram.timer` and `engram-api.service` are
  left off (and disabled if a previous install enabled them).
- **The wiki add-on (`addons.wiki`): `wiki_search` / `wiki_fetch` / `wiki_write` are MCP tools
  again, opt-in.** The `wiki/vault` row joins the registry (always built, no Cargo feature;
  `engram-app addons list` shows it). `21770b2` (merged as `53fada3`) took the three tools out of
  the MCP server because an install with no vault could only answer "has no vault configured", and
  said to bring them back "when a host actually has a vault". This is that, reversed as an opt-in
  rather than as the old always-on: the tools are listed and served only where the wiki is on for
  the tenant, and **an install with no vault lists exactly the two recall tools 1.9.2 listed** (same names,
  descriptions and schemas; the Codex read-only annotations are the only addition).
  - **`addons.wiki: auto | true | false`** (default `auto`). On for a tenant when the value is not
    `false` and the tenant declares a non-blank `vault:`; `auto` and `true` serve the same tenants
    (`true` with no vault anywhere is reported as a problem, `auto` is silent). An unquoted
    `yes`/`on`/`no`/`off` reads as the matching word. A value that is not a mode (`Auto`, `y`, a
    number, a list, a mapping) **loads** with the wiki off and is reported, so a config that carries
    it keeps loading on every 2.x binary and on a 1.9.x (which ignores `addons.wiki`). Rust
    (`Config::wiki_selection`, `Tenant::wiki_gate`) and `bin/engram_addons.py` read it the same;
    the shared fixture's `wiki_modes`, `wiki_footprint` and `wiki_cases` pin the words, the
    footprint and the problem texts, and CI runs the real binary and the Python helper on one
    `addons: {wiki: on}` config and compares them. `engram.yaml.example` gains `wiki: auto` under
    `addons:`. An `install.sh` from before this change stops on `addons.wiki` as an unknown key.
  - **`engram-app addons list`** reports the wiki row (`selected` is whether it is on for at least
    one tenant) and a `config.wiki` block: `mode` (`null` for a value that is not a mode), `raw`,
    `source`, `effective`, `tenants` (every tenant, true where on) and `problem`. It is `null` when
    no config loaded. Additive: `registry_version` stays 1.
  - **MCP.** The tools come back from `pre-2.0-local` (schemas, annotations and handlers; nothing
    else of that file). `tools/list` reloads the config and falls back to the session's start-up
    answer if it cannot be read; each call re-checks the gate, so `addons.wiki: false`, a removed
    `vault:` or a removed tenant stops the tools on the next call without a restart, and a moved
    vault or changed `agent_subtree:` stops them and asks for a new session. A refused call is a
    tool error (`wiki_search is not available: <reason>`). Only `wiki_write` is not read-only.
    `memory_recall` describes the selected graph add-on: the `pre-2.0-local` text under `graphiti`
    (where the local legs are suppressed), the 1.9.2 text otherwise.
  - **Redaction (behaviour change).** `wiki_search` redacts title, breadcrumb and text of what it
    returns (it returned the raw text; ranking still uses the raw text); `wiki_fetch` matches
    `heading` as written or as redacted, so a heading copied from search output resolves, and its
    "no section matching" error lists redacted breadcrumbs; `wiki_write` refuses a path for which
    `looks_secret` is true (each segment tested alone, and an `sk-` inside a word such as `task-` does not count, so a long
    ordinary path passes), without
    echoing it.
  - **Daemon.** The `wiki` task spawns `engram-wiki-index` only for wiki-on tenants, one per
    tenant. A mode that is not a mode, `false`, no tenant on, the vectors off or an unsupported
    provider are stamped skips (not listed as failed). **Behaviour change:** the wiki on with
    `engram-wiki-index` not installed was a silent skip and is now a failed task (the log says to
    run `install.sh`). A child that exits 4 is a failure with its own log line, not a skip. `health`
    reports `wiki` (`mode`, `tenants`) and `wiki_problem`.
  - **`engram-wiki-index`** runs `Tenant::wiki_gate` first and exits **4** with the reason while the
    wiki is off or the tenant has no vault, before any switch, provider or Qdrant check (it
    replaces the old no-vault error), so `--rebuild` and `--dry-run` cannot create or recreate a
    collection while off.
  - **Installer.** `--silverbullet` while the wiki is off exits 2 and places nothing; **behaviour
    change:** on an install with no vault it used to warn and carry on. `engram-wiki-index` is
    installed where the wiki is on or a copy exists (refreshed, never deleted) and is not installed
    on a fresh install with the wiki off. The selection is read from the built `engram-app addons
    list --json`, else `bin/engram_addons.py`; there is no shell parser. The run ends with `wiki: on
    for N tenant(s)` or `wiki: off (<reason>)`. Switching the wiki off never deletes a vault, an
    `engram_wiki__*` collection, a running editor, `silverbullet.env`, the Traefik route or an
    installed binary.
  - **Atlas.** `/api/atlas/tenants` gains a per-tenant `wiki` and an install-wide `wiki` block
    (`mode`, `raw`, `effective`, `problem`); `wiki_url` is `null` where the wiki is off, and the
    UI hides the Wiki nav item (off everywhere), the "Open wiki" link and the wiki suffix, and
    shows the mode read-only. The config editors preserve `addons.wiki`.
  - **Codex.** The `AGENTS.md` block names `wiki_search` then `wiki_fetch` "where the server also
    lists" them: one static sentence, so the block still reads no config and `status` cannot drift
    when a vault is added or removed.
  - Not changed: the SilverBullet path still hard-codes `homelab|mjsv|bbhost|dseclab`, and Atlas
    still builds a link for a tenant that has no editor container.
- **Recall: the legs run at once, a fused Graphiti mode, and a relevance floor for the hook.**
  Measured on a copy of a real store (78 memories, 42 on-topic and 8 off-topic prompts, bge-m3):
  the right memory was in the hook's top 4 for every on-topic prompt, but every off-topic
  prompt injected 4 memories too, because RRF fuses by rank only and nothing set a floor.
  - **Concurrent legs.** Keyword, vector and graph now run concurrently, so a recall costs its
    slowest leg rather than the sum. The keyword leg runs on the blocking pool: its SQLite
    calls could stall the runtime, and with it the hook's own deadline. In the hook (fast mode)
    every leg has its own deadline (vector and graph 2/5 of `recall.inject.timeout_ms`, keyword
    3/5), so a stalled Neo4j costs the prompt its facts (`legs.graph: fast: timed out after
    ...`) and not its keyword results, and the hook shuts its runtime down without waiting for
    a leg that outlived its deadline.
  - **The hook never waits for the keyword index.** A current index answers. A missing, stale
    or locked one (200 ms lock wait; it was 3 s, which no async deadline could interrupt) is
    skipped: the store is scanned (same BM25 ranking) and the index is synced after the
    answer. Measured on a busy disk: a first index build took 14.7 s for 78 memories, so the
    old sync-first hook injected nothing on every prompt until the index existed; the scan
    takes about 60 ms. `KeywordIndex::is_current` is the new read-only check. With the
    `sqlite` graph the hook no longer creates a missing `graph.db` on the runtime thread.
  - **`recall.graphiti_fuse`** (default `false`). Under `addons.graph: graphiti`, full recall
    returns Graphiti's order alone, so a memory whose episode is not yet extracted (about 40 s
    each, capped per daemon run) is invisible to `memory_recall` until then. With the switch,
    Graphiti's ranking is one RRF voter among the keyword and vector legs (`hybrid.weights`),
    Graphiti's records keep their facts, and a failed Graphiti leg degrades to the local legs
    (reported in `legs.graph`) instead of failing the recall. `memory_recall`'s description then
    reads "... keyword index, vector search and the Graphiti graph, fused."
  - **Cosine scores on results.** The vector leg keeps scores for its top 64 (one request, no
    second embedding; only the top `k * 2` vote). Each result carries `cosine`, or
    `cosine_at_most` when the leg answered without scoring it (the window's lowest score, or
    the Qdrant threshold). Both are omitted when nothing is known.
  - **`recall.inject.min_cosine` / `floor_mode`** (default off). A floor on the cosine of
    injected memories. `shadow` (the default mode) changes nothing and appends one line per
    prompt to `logs/rust-recall-inject/floor.jsonl` (mode 600; the redacted first 300
    characters of the prompt, each result's scores and keep/drop decision, the legs and the
    elapsed time; rotated at 4 MiB). `enforce` also drops the memories under the floor. A
    memory with no score (the vector leg failed or timed out, or it is not indexed yet) is
    always kept, and the floor runs before the per-session dedup, so a dropped memory can still
    be injected later in the session. On the measurement above, 0.45 removed every off-topic
    injection and lost no on-topic hit. That evidence is one store, so start in `shadow` and
    look at the log before enforcing. A `min_cosine` outside (0, 1) and any `floor_mode`
    other than `enforce` are read as off and as `shadow`, rather than making the config fail
    to load (which would turn the hook off).

## 1.9.2 — power-cut safe writes

- **A power cut no longer empties memories.** On 2026-11-27 the power failed 30 seconds after a
  batch of graduations: 15 memories were left empty. `save_memory.sh` wrote straight into the
  file and returned while the bytes were still in the page cache, and graduation then deleted
  the staged candidate, so neither copy survived. Every store writer now goes through
  `memory_write_durable` (`memory_lib.sh`): a temp file in the same dir, `sync`, a rename, then
  a sync of the dir. When it returns the memory is on disk, and a cut at any moment leaves the
  old file or the new one, never an empty or torn one. `save_memory_content_only.sh` uses it too.
- **The harvest does the same** (`durable_write`) for staged candidates and for its watermark
  file: a candidate is on disk before the watermark moves past the turns it came from, and a
  torn `state.json` (which reads as empty, so every transcript again from byte 0) cannot happen.
- `tests/e2e_merge_undo.sh` (opt-in, `ENGRAM_E2E=1`) carries the source snapshot that merges
  require since freshness checking, and its stacked-merge case gives the second merge a fresh
  snapshot so that only the outstanding-merge rule can refuse it.

## 1.9.1 — every engram function for all three agents

- **Hermes gets automatic recall.** `integrations/hermes/engram-recall-hook.py` is a `pre_llm_call`
  shell hook: Hermes sends the turn, the adapter hands the user's message to `engram-recall-hook`
  (with `--slug <store>`, so the store does not depend on where Hermes runs) and returns the
  `<relevant-memory>` block as `{"context": ...}`, which Hermes appends to the user message. It
  fails open. `install.sh` registers it once under `hooks:` in `~/.hermes/config.yaml` (checked as
  YAML before and after); Hermes asks for its usual one-time consent (`hermes --accept-hooks`).
- **opencode gets the rest.** The installer links the `memory-*` skills and commands Claude Code has
  into `~/.config/opencode/{skills,command}`, and keeps an `AGENTS.md` block on when to recall and
  how to save (`integrations/opencode/AGENTS.engram.md`). It no longer adds its recall plugin next
  to a plugin that already runs `engram-recall-hook` (the memories would arrive twice).
- `managed_block` is the one mechanism for the agents' instruction files (Hermes `SOUL.md`, opencode
  `AGENTS.md`): updated in place between markers, a hand-written engram section left alone.

## 1.9.0 — every night reads everything new

A full run on 2026-11-26 found the encode stage 430 transcripts (8.7 M chars) behind: harvest read
4 transcripts a run, one window each, on a daily timer. The graph synced 25 memories a night, and
the daemon killed any task after an hour. Every cap now defaults to 0 = none:

- **Harvest** reads every transcript with new content (`harvest.max_files_per_run: 0`) and each to
  its end in one run, one model call per window; progress is saved after every window, so a run cut
  short loses one window, not the night. A chat still being written is skipped (`idle_minutes`).
- **Graduation** has no model-time budget (`auto_graduate.llm_budget_seconds: 0`).
- **Curate** attempts every cluster (`auto_curate.max_merges_per_run: 0`).
- **The daemon** has no per-task timeout (`daemon.task_timeout_seconds`, 0) and the graph syncs
  every pending memory (`daemon.graph_sync_limit`, 0); each stage bounds its own model calls.

Every cap still applies when set. The first night on a store with a backlog runs for hours; after
that a night processes one day.

## 1.8.1 — graduation lets public values through

- The graduation secret scan quarantined any candidate with a long hex or base64 run, so a fact
  holding a contract address never graduated (4 of the 804 queued on the author's store, and
  every future one). It now uses the same allowlist as curate (`engram_secrets.classify_values`):
  any masked match that is not a public value still quarantines (no originSessionId exception:
  graduation writes the body as it is), and the harvested `name` is scanned too (it becomes the
  file name). Reviewed: CLEAN, its three LOW findings fixed with tests.
- A path is public only when its masked run starts with `/` ("abandon/ability/..." is a seed
  written with slashes, not a path).
- The flaky `a_stalled_vector_leg_does_not_starve_the_local_legs` test asserts against a 4 s
  budget instead of 1 s: same claim (the vector leg does not eat the whole budget), CI headroom.

## 1.8.0 — the pipeline drains on its own: nothing waits for a person

A full run on 2026-11-26 showed four places where "autonomous" work stalled until someone stepped
in. Each is now resolved by the pipeline itself.

- **Graduation drains the whole queue.** It evaluated 8 candidates per run in name order, and holds
  that never change took 7 of those slots, so with the daily timer one candidate a day was really
  evaluated against an intake of 150-250 (804 queued; about 200 a day would have expired
  unevaluated). Now every staged candidate goes through the cheap gates each run (noise, provenance,
  confidence, dedup, denylist, secret scan), user-direct first and then oldest first:
  - a failed provenance or confidence gate is terminal: the candidate moves to `.staging/.expired/`
    (recoverable) instead of coming back every run; an unreadable frontmatter is held, not judged;
  - the injection check, the only model call, is bounded by `auto_graduate.llm_budget_seconds`
    (1800), each call capped to what is left of it, and stops after 3 failures in a row (a reply
    with no verdict counts as a failure, it no longer quarantines); what does not fit is deferred to
    the front of the next run; the secret scan runs before the model; one run at a time (lock);
  - a near-copy of something graduated earlier in the same run is dropped;
  - `max_per_run` defaults to 0 (no cap); the Telegram run summary shows TTL expiries and model time.
- **Earlier merges settle.** A merge could not touch a file of another merge still inside its
  30-day undo window, which locked 18 live memories out of curation. A merge nobody undid for
  `auto_curate.settle_days` (7) now settles when needed: its backup moves to `.trash/` (as the
  probation sweep does at 30 days) and its UNDO record closes, only after the new umbrella was
  written. A younger one still blocks.
- **Addresses and paths reach the umbrella.** Which masked values are public is decided by an
  ALLOWLIST of shapes that cannot be a secret, over the whole cluster
  (`engram_secrets.classify_values`): an EVM address (`0x` + 40 hex), a chain bech32 address, a
  filesystem path (starts its word, not in a URL, lowercase, short segments that are neither hex nor
  a letters-and-digits token, no secret word
  in its paragraph after NFKC, invisible-character removal and `_`/`-`/camelCase splitting). A bare
  hex is never public, labelled or not: a tx hash and a private key are the same 64 hex, and three
  review passes broke every label rule (they served 3 values on the author's store). The distiller swaps each for a stand-in
  (`«v1»`, with a letter no source uses) in one pass over the scanner's spans; the model, the
  checklist and the appendix only see the stand-in, and the final document gets the original back.
  Everything else stays masked: every sample of the shared secret corpus, a bare 64-hex key, a
  base64 secret, `nsec1...`. A cluster holding a masked value that is neither public nor a
  credential is held before distill (it cannot be restored); curate also reconciles after distill
  and holds an umbrella the writer's secret guard would block.
- **A skipped cluster is not distilled again for nothing.** A cluster skipped after a distill call
  for a deterministic reason (bloated, REJECT, malformed, waiting for an earlier merge to settle) is
  remembered in `.curate_skips.json` and retried when one of its files or a deciding setting
  changes, or `auto_curate.retry_days` (7) pass. A down reviewer or a failed write is not remembered.
- **Reviewed** by independent Opus 5.5 xhigh passes. The first found the public-value design was a
  denylist and would have restored real keys (HIGH); the second broke the first allowlist twice (a
  label anywhere in the window let "signing key (HMAC-SHA256): <hex>" through; a URL's API key
  passed as a path). All findings are fixed with tests. Trade-off, measured: 121 of 1125 live
  memories hold a value that cannot be told apart from a secret, so their clusters are held rather
  than merged with the value masked away.
- **Security (pre-existing, all detectors):** a seed phrase written with a space ("seed phrase:",
  "recovery phrase =", "seed words:", "mnemonic (BIP39):") or the way a model writes it
  (`**Seed phrase:** words`, the words in backticks or quotes, or in a code block below the label)
  was neither masked nor blocked, in Python (`engram_secrets`), the shell writer guard
  (`memory_lib.sh`) and the Rust crate (`engram-secrets`). All three gain a second arm for these
  forms that needs 12+ BIP39-shaped words (3-8 letters), so prose about seeds ("Seed phrase:
  per-shop, shared by every till") is not blocked; the original arm is unchanged. The writer guard
  adds a whole-file pass for the multi-line form, reads no-break spaces as spaces (glibc
  `[[:space:]]` does not) and greps with `-a` (a stray Latin-1 byte hid a line's hit). The shared
  corpus has every form, and the Python side now checks the corpus too (only Rust did).
  **Known gap, next step:** a seed written as a numbered list, under a label outside the list
  ("Seed:", "Secret phrase:", pt-BR labels) or with no separator still passes; the fix is a
  detector by the BIP39 wordlist (12+ consecutive list words), measured on the store first.
- The writer-guard check runs line by line like save_memory.sh's grep; settle closes the UNDO record
  before moving the backup, and an UNDO whose umbrella was absorbed since is refused.

## 1.7.4 — memory frontmatter is read the way it is written

Measured 2026-11-26: 63 of 1120 live memories and 38 of 804 staged candidates had a `name:` or
`description:` that is not valid YAML (`description: Standing rule: all projects ...`, or a value
that opens with a quote and continues after it). The Python stages read the whole block as `{}`:
curate skipped those memories as untyped, and graduation held those candidates as "provenance
unverified" on every run. Sorted by name, they took 7 of the 8 per-run slots, so one candidate a
run was really evaluated. The Rust recall was already lenient.

- **New `bin/engram_frontmatter.py`.** Strict YAML first; only on failure, each top-level
  `name:`/`description:` span that is not valid on its own is read as text and the block is parsed
  again. A valid span is never touched, a quote that never closes gives up (`{}`), and a block that
  fails to construct (an impossible date) reads as `{}` instead of crashing the stage. Curate
  (`_fm`, `_fm_raw`) and graduation (`parse_frontmatter`) read through it. Generated umbrellas are
  still validated strictly.
- **The dedup cache is rebuilt once.** Vectors cached for the memories that used to read as `{}`
  had been built from the body alone; the cache key changed, so every memory is re-embedded once.

## 1.7.3 — curate merges keep the concrete facts, and say what they kept

Measured on the author's store: two automatic merges logged "near-lossless" with a prose score of
0.0 while 44 and 58 concrete tokens of their sources were gone (commands, flags, class names,
`file:line` refs, paths outside seven roots). An audit of all 18 outstanding merges found the loss
concentrated in the four largest.

- **More facts are kept verbatim.** The distiller's restated-facts appendix now also covers what a
  note marks as code (any backticked span up to 80 chars: commands, flags, identifiers, error
  strings), every line of a fenced code block (where commands live; fences are paired by state, and
  only a fenced markdown document is not code: a fenced YAML file is), bare short git refs, paths under any root including `~/`
  and `$HOME/`, more file types (`.rs`, `.md`, `.json`, `.yml`, `.conf`, ...; a memory file's own name
  is not a fact, nor is a bare subsection label naming a file) and "porta N". Code, refs and env vars count as present only as the exact whole token
  (the word "keep" is not the `--keep` flag, nor is `--keep-alive`; `ENGRAM_URL` is not
  `ENGRAM_URL_FALLBACK`), and only in the body the umbrella keeps (a token the model wrote into its
  own frontmatter is not kept). The redaction placeholder is never taken for a fact.
- **The appendix is smaller and readable.** A short source line is restated once and carries all
  its missing tokens with their context; it used to be repeated under every token it held. Long
  lines fall back to one entry per token, and a token inside another missing one FROM THE SAME
  LINE is listed once.
- **Merging an umbrella again is stable.** Its earlier appendix is read back as plain lines, and each
  line is itself a verbatim fact (restated whole), so a re-merge keeps those facts at the same size,
  including a command that came from a fenced block and has no other marker once restated, and the
  rest of a line that only contains a rule ("stop electrs; never stop elementsd first"). Only our own
  "(from x.md)" tags are removed from those lines. Caveat extraction no longer swallows a fence
  marker into the rule. Before, each generation stacked one more
  "(from x.md)" tag, nested the whole old entry inside the new one, and turned the appendix headers
  into caveats ("Caveats / rules - ..."). A caveat already inside a restated line is not repeated.
- **A merge that did not compress does not apply on its own.** When the appendix is more than half
  of the umbrella (`auto_curate.max_appendix_ratio`, default 0.5) autonomous runs skip the cluster
  and the others queue it with the reason, without paying for a review call. Only what THIS rewrite
  dropped counts, over the part of the doc that is not carried: lines carried from an earlier
  merge's appendix are never shown to the model, so in the numerator they would keep a merged
  umbrella from ever being merged again, and in the denominator they would dilute a real loss.
- **A merge that would mask a txid, an address or a full hash is held.** The distiller masks every
  long hex/base64 run before the model sees it, so those values could never reach the umbrella and
  were lost with the absorbed sources (about 65 of the author's money memories hold one). Like a
  credential, such a merge is now held instead of written without them. Session ids do not count.
- **Holds cost nothing and take no slot.** The umbrella body is always redacted, so the credential
  and public-value holds are judged from the sources before a distill call. `max_merges_per_run`
  now counts merge attempts, so held clusters (which never clear) no longer use up the run.
- **A credential hold no longer prints the credential.** It printed the first 50 chars of each,
  i.e. a whole GitHub or AWS token, into the daemon log. It reports a count now.
- **Honest notices.** "auto-merged (near-lossless) ... prose-cov 0.0" becomes "N/M concrete facts
  kept, K only in the appendix (X% of the doc); prose rewritten". The old number was the share of
  source sentences copied word for word, so any rewrite scored about 0.

## 1.7.2 — umbrellas with a colon in the description, and orphan graph rows

- **Fixed: curate held clusters forever.** The umbrella (and the harvest candidate, and the memory
  written on graduation) put the description into the frontmatter as a plain YAML scalar. A real
  description such as `Fake OTC (live on prod): a Mesa ...` holds `": "`, which is a YAML
  `ScannerError`: curate logged `HOLD (malformed umbrella)` on every pass for those clusters, and
  harvest/graduation silently read an empty name and description. The description is now written as
  a JSON string (valid YAML double-quoted), and one test covers all three builders.
- **Fixed: memories that left the store stayed in the graph.** The native graph sync pruned graph
  rows for deleted memories only on a pass with no `--limit`, and the daemon always runs with
  `--limit 25`, so merged and quarantined memories piled up (134 on the author's store). `--limit`
  caps re-extraction only; the directory listing is always complete, so the sync now prunes on every
  pass, and refuses to prune against an empty listing (an unmounted store must not wipe the graph).

## 1.7.1 — logo names the agents

- **Logo:** three chips under the tagline (Claude Code, opencode, Hermes Agent) and an `aria-label`
  that lists them.
- **Repo:** removed the finished plan and review notes (`IMPROVEMENT_PLAN.md`, `PR34_*.md`,
  `engram-vector.md`) from the root. Nothing linked to them.

## 1.7.0 — neuro-inspired memory for AI agents: opencode and Hermes join Claude Code

engram is no longer "memory for Claude Code". Three agents share one store, and each one's
conversations feed the same encode, consolidate, fixate pipeline.

- **opencode:** `install.sh` registers the `engram` MCP server (`opencode mcp add --global`) and
  installs `integrations/opencode/engram-recall.ts`, a v2 plugin that appends the
  `<relevant-memory>` block to every prompt, once per distinct prompt (opencode can fire the hook
  twice). `--opencode` / `--no-opencode`.
- **Hermes Agent:** registers the Rust `engram-mcp` (it used to register only the Python vector
  server) and keeps a managed `<!-- engram:begin -->` block in `SOUL.md` that tells the model when
  to recall and how to save. A hand-written engram section is left untouched.
- **Harvest from every agent:** `bin/engram_sources.py` exports opencode (`opencode.db`) and Hermes
  (`state.db`) sessions as Claude-shaped transcripts under `<store>/.sources/`: user and assistant
  text only, never tools, reasoning, synthetic parts, sub-agents or cron. Harvest runs it first and
  reads that directory too. It sits outside the project's `*.jsonl` so Claude Code's session list is
  unaffected, and a rewrite only ever appends, so the byte-offset watermark stays valid.
- **Docs:** README, ARCHITECTURE and the logo now say "neuro-inspired memory for AI agents", with a
  per-agent support table and an "Agents" section describing the three adapter seams.

## 1.6.0 — the Python Graphiti stack is gone

Completes 1.5.0. Nothing in the tree builds, installs, registers or reads Neo4j any more.

- **Removed:** `graph/` (Graphiti scripts, `docker-compose.yml`, the `mg_*` modules, the
  `engram-graph` MCP server), `bin/memory_recall.py` and the Python recall hook, their tests,
  and the daemon's `export` and `reconcile` jobs (Graphiti-only). The 315 MB graph venv is no
  longer built; `install.sh` removes a registered `engram-graph` Graphiti MCP server instead.
- **Daemon:** the `graph` task runs the Rust SQLite sync and nothing else; a config still on a
  removed backend fails the task with the migration step instead of running a writer.
- **Atlas, the Python API and the TUI** read the SQLite graph (stdlib `sqlite3`) and call the
  Rust recall. Atlas needs FastAPI, which used to come from the graph venv: give it its own
  (`python3 -m venv ~/.claude/atlas/venv && ~/.claude/atlas/venv/bin/pip install fastapi uvicorn`).
- **Upgrading:** install every binary, not just some. A daemon pass on 1.5.0 failed its vector
  task because an older `engram-index` still rejected `graph.backend: sqlite` at config load.
- Tests no longer write into the real `~/.claude/logs/daemon.log` (they appended fake `FAILED`
  lines there).

## 1.5.0 — SQLite is the graph: Neo4j and Graphiti are gone from the Rust side

**Breaking.** `graph.backend` is `sqlite` by default, and `native` (Rust writer into Neo4j)
and `graphiti_compat` (the Python Graphiti graph) no longer run. A config that still says
one of them LOADS, because `engram-graph-to-sqlite` has to read it to migrate; the graph leg
of recall and the sync then stop with `graph.backend: <old value> was removed in 1.5.0.
Copy the graph once with engram-graph-to-sqlite, then set graph.backend: sqlite`,
and recall keeps answering from the keyword and vector legs meanwhile.

- **Migrating an install that has the old graph:** run `engram-graph-to-sqlite` (read-only on
  Neo4j; it fails unless memories, facts, embedded facts and triples all match), set
  `graph.backend: sqlite`, and the Neo4j container can be stopped.
- **Removed:** the Cypher for the native path (the Rust code is now ~2,000 lines smaller),
  the Graphiti compatibility leg and its child process, the legacy import/bootstrap, and the
  binaries `engram-graph-sync`, `engram-graph-recall-eval`, `engram-tenant-migrate` and
  `engram-graph-facts`, which only served those. `engram-graph` keeps a read-only Neo4j
  reader used by the one-time copy.
- The Python Graphiti scripts under `graph/` and their tests are still in the tree; they are
  inert on a `sqlite` install and go in the next release.

## 1.4.0 — the native graph can live in SQLite (opt-in: `graph.backend: sqlite`)

`graph.backend: native` still needed Neo4j: the Rust code wrote the same Cypher into it. On the
reference install one statement of that graph (the facts read the prompt hook runs on every
prompt) cost ~500 ms, and Neo4j held a 1.4 GB JVM on another host.

`graph.backend: sqlite` keeps the native model (`EngramMemory` / `EngramFact` / `EngramTriple`,
scoped by tenant and slug) in one local file, `<engram home>/index/graph.db` (override with
`ENGRAM_GRAPH_DB`). Nothing changes by default.

- **Same answers.** `engram-graph-to-sqlite --verify` copies a store out of Neo4j (read-only) and
  runs the same reads against both: on the reference install the facts, keyword and semantic reads
  agreed on every probe (semantic score difference ~1e-7). `recall_precision_eval.sh` passes on the
  SQLite backend and the injected text is identical for 8/8 prompts.
- **Faster.** Prompt hook median 442 ms -> 185 ms on top of 1.3.0 (862 ms before it).
- **Less written, nothing lost.** The `EngramEntity` nodes and `MENTIONS` / `SUBJECT` / `OBJECT`
  edges (38,897 nodes and ~121,000 relationships there) were written on every sync and read by no
  query, so the SQLite schema does not carry them. Facts and triples are copied through their
  memory, so retired orphans stay behind.
- The legacy Graphiti surface and the tenancy migration are not implemented on SQLite and say so.
- The daemon no longer waits on Neo4j when the backend is `sqlite`: a Neo4j that is down or gone
  does not defer the graph sync, and `export` / `reconcile` are a permanent skip, not a failure.

## 1.3.0 — the prompt hook no longer reads the whole store

Every prompt, `engram-recall-hook` listed the memory directory, opened and tokenized every
`.md` file (about 1,100) and ranked them in memory before making a single network call. On
the reference install that was most of the hook's ~860 ms.

The keyword leg now ranks from a persistent SQLite index (`<engram home>/index/keyword-<slug>.db`,
derived data, safe to delete). A prompt reads only the postings of its own query terms, and
a sync is a directory listing plus a re-read of the files whose mtime or size changed. Median
hook latency on the reference install: 862 ms -> 421 ms.

- **Same ranking, bit for bit.** The index reuses the same tokenizer, field weights and the
  same `term_score` function as the in-memory BM25 (it is deliberately not SQLite FTS5, whose
  tokenizer and scoring would have changed the hard-won precision). A test holds the parity;
  `recall_precision_eval.sh` passes and 8/8 prompts inject identical text before and after.
- **Never trusted blindly.** A tokenizer or stopword change alters a fingerprint and the next
  sync rebuilds the index. If the index cannot be opened or written, the leg falls back to
  scanning the store and says so in `legs.keyword`.
- Only the memories that survive rank fusion are read from disk. `load_file` refuses any name
  that is not a bare `*.md` file name, so a hostile vector payload or graph node cannot point it
  outside the store.

## 1.2.3 — the daemon runs once a day by default

`engram.timer` fired every 30 minutes (`OnCalendar=*:0/30`, plus `OnBootSec=5min`), so every
install started a pass 12 times a day and every reboot. The shipped default is now one pass
at 05:00 (`OnCalendar=*-*-* 05:00:00`, `Persistent=true` so a missed run happens at next boot).
The daily default intervals are 22 h instead of 24 h, so a tick a few seconds earlier than
yesterday's stamp does not skip a day. Existing installs get the new timer on the next
`update.sh --apply`; a custom hour is edited in the installed unit.

## 1.2.2 — a permanent skip is not a failure

1.2.1 made `--once` / `--force` exit 1 when a task returns `False`. Under `graph.backend: native`
the `export` and `reconcile` tasks return `False` every tick because there is no native version
(a permanent skip by design, logged as `SKIPPING`), so the unit showed `failed` on every tick
and could never go green. They now return `None`; `False` keeps meaning "deferred or failed".

## 1.2.1 — the nightly curate runs again, and a failed task no longer looks green

Two fixes found while auditing the autonomous pipeline on 2026-11-25.

### curate: `engram_secrets.credentials()` is back (it was never committed)

`memory_auto_curate.py` (credential reconciliation, 7e0aac9) calls `engram_secrets.credentials()`,
but that function and `CREDENTIAL_RE` only ever lived in the deployed `~/.claude` copy. When
`update.sh` reinstalled the repo's `engram_secrets.py` on 2026-11-22, every curate run crashed
with `AttributeError` — 164 times in three days, retried every 30 minutes, near-duplicate
memories never merged. `CREDENTIAL_RE` is high precision on purpose (seed phrases, known key
prefixes, `Bearer`, WIF, `name=value` with 16+ chars and a digit): txids, EVM addresses and UUIDs
must not block a merge. The module self-check covers both directions.

### daemon: `--once` / `--force` exit 1 when a task failed

`tick()` already refused to stamp a failed task, but nothing told systemd, so the unit showed
`Finished` while curate crashed on every tick. `tick()` now returns the names of the failed
tasks and `--once` / `--force` exit 1 if there are any. Behaviour change to know: a task that
*defers* because a dependency is down (Neo4j, Qdrant, generate backend) also returns `False`,
so the unit now shows `failed` for that tick too. It is retried next tick as before.

## 1.2.0 — the Rust engine, tenanted identities, and recall that answers the prompt

Everything merged since 1.1.0 (2026-08-15): the Rust core (markdown retrieval, hybrid recall,
native graph, vector indexing, an embedding server, the lifecycle runner), multi-tenant agent
identities and the wiki corpus over them, atlas + SilverBullet + shared web auth, encrypted
off-host backups, `update.sh`, and **two rounds of recall precision** — the difference between
injecting *something* and injecting *what the prompt asked for*.

Read the recall sections first if you only read one thing: they change what lands in context on
every prompt. The multi-tenant sections change how a store is addressed, so read those before
migrating anything shared. `./update.sh` is the safe way to move a live install (dry-run first);
switching to `engram-embed` requires rebuilding the vector index once — see that section.

### recall: the prompt-hook injection now answers the prompt (two rounds)

The hook injects on **every** prompt, so an injection that is merely present is a bug.
Two rounds, each measured before and after against the live store (885 then 895 memories):

- **2026-11-21.** The BM25 tokenizer had no accent folding (`moises` vs `Moisés`) and no
  function-word filter, so `de/da/do/eu/quanto/custa` put an unrelated TeamSpeak memory
  (23.8) above the energy-bill memory the prompt named (16.0). Now: Latin diacritics folded,
  a pt/en function-word list applied **before** the fold (so `nó` = Lightning node survives)
  with an ALL-CAPS exemption (DAS/NAS/SIM are content). The graph leg's
  `DISTINCT fact LIMIT 6` (unordered, bare `CONTAINS`, so `esta` matched `restarts`) became
  word-boundary regex with an exact>partial score and deterministic ordering.
  `recall.hybrid.weights` and `vector_store.recall.threshold` were documented and parsed but
  **inert in Rust** — both are honoured now. Qdrant gotcha: on `/points/query` the field is
  `score_threshold`; **`min_score` parses and does nothing** (verified against server 1.20.2).
- **2026-11-22 — the first round was not enough.** A prompt that NAMED four memories injected
  none of them. `tokenize()` emitted a compound id as one token, so `reference-robosats-gateway`
  was a single token and the query word `robosats` could never reach the **name** — the field the
  ranker weights most. It now emits the whole token *and* its parts. The `name×3 / desc×2`
  "field weighting" copied from Python is **inert under BM25** (term frequency saturates) and only
  inflates `avgdl`, which penalises every real memory; field weighting is now real boosts in
  `Indexable::fields()`. Query terms are deduped; the length filter counts characters, not bytes.
  `engram-store::load()` skipped only `MEMORY.md`, so the 91 KB `MEMORY_FULL.md` was ranked as if
  it were a memory — `is_index()` excludes `MEMORY*.md`.
- **Fusion is not a tuning knob.** RRF counts votes, not confidence: with `k_rrf=60` and 8
  candidates per leg, any document in two legs (≥2/68) outranks any document in one (≤1/61).
  The lever is a **floor per leg**. `vector_store.recall.threshold` is calibrated on this store at
  **0.67** (no-match prompts top out at 0.572/0.657 cosine; real matches score 0.683–0.725).
- **New tooling:** `engram-recall --fast "<prompt>"` runs the hook's own recall (it prints JSON;
  there is no `--json` flag) — the only way to see the legs without sending the prompt.
  `tests/recall_precision_eval.sh` asserts **outcomes** on five real operator prompts (which
  memories must appear, which are forbidden) and prints which binary it is testing, because a stale
  binary once silently passed it.
- **Measured outcome:** the prompt that named `robosats` went from 0/4 to **4/4** at lexical
  58.8 / 45.3 / 38.5 / 32.4 with everything else under 19.

### auto-curate reviews itself — no external review CLI

The auto-curate gate was the last hard external dependency in the live pipeline: an advisor CLI
with a headless-LLM fallback, and autonomous mode was **fail-closed without it** — on any advisor
outage the nightly curate silently mutated nothing. `review_gate` is now `self` (default) or
`human`, and self-review calls `engram_llm.generate(role='verify')` — the same backend harvest,
distill and extraction already use, so it adds no dependency at all. The safety contract is
unchanged and still fail-closed: one `VERDICT` token on the last line or DEFER (an injected memory
can never spoof an approval), full redaction of the umbrella and its sources before the model sees
them, credential reconciliation before the review. Real safety stays reversibility: `.quarantine/`
30d, `.trash/` 90d. Legacy `review_gate: codex|auto` maps to `self`.

### `memory_auto_curate.py` re-execs under the vector venv

The manual path ran under system `python3`, which has no `qdrant-client`; the import failure was
caught as "vector store unavailable — nothing to do" **with exit 0**, so the curator had been doing
nothing since 2026-09-24 while its caller reported success. It now re-execs once under
`ENGRAM_VECTOR_PYTHON` / `~/.claude/vector/venv` when the client is not importable
(`ENGRAM_CURATE_REEXEC` guards the loop) and an unreachable store **exits 2** with the error on stderr.

### the cold memory index is index, not memory

A store may split its index into a hot `MEMORY.md` (loaded every session) and a cold
`MEMORY_FULL.md`. The scripts only knew the hot one: `memory_audit.sh` reported every cold memory as
"not indexed" (663 of 781 on a real store) and audited `MEMORY_FULL.md` itself as a malformed
memory, so a review set of 672 files hid ~19 real findings; `save_memory.sh` re-added cold memories
to the always-loaded index; `delete_memory.sh` left dangling lines. Also `memory_index_remove_line`
silently kept a line when it was the last in the file (`grep -v` exits 1 when it selects nothing,
which skipped the `mv` while still reporting success). The Rust store now excludes `MEMORY*.md`
from the scan entirely, so the derived index can never win a ranking.

### plain HTTP to Neo4j on a network you already trust

`neo4j_http_url` rejected a remote `http://` with "use https://". The recall clients reach Neo4j
over the tailnet, which is WireGuard-encrypted at the wire, and rustls/webpki roots make a private
CA unusable. An explicit endpoint is now allowed on plain http (scheme shape still validated);
https stays the right answer on a network the operator does not trust.

### Known at this release

- **No abstain rule.** A prompt with nothing relevant still gets `recall.inject.k` memories
  (measured: lexical top 12.0 where real prompts reach 30–58). The graph leg has no score at all,
  only `recall.inject.max_facts`, so an abstain rule must gate three producers, not two. → #51
- **The keyword leg has no floor** (the vector leg does). A relative floor (~0.4× the leg's own
  top) separates cleanly on the prompts in the eval. → #52
- **`bin/memory_keyword.py` / `bin/memory_recall.py` are a second, worse implementation** of the
  ranking — no accent folding, no field boosts, the vector leg ignores the threshold. Used by the
  TUI and `engram_api.py`, not by the prompt hook or the MCP tools. → #53
- **Tokenizer parity gap, documented in code:** `.` `/` `:` are separators in Rust and joined by
  Python (`127.0.0.1:6333` is five tokens here, one there).

### remove the wiki tools from the MCP server

#### Removed
- **`wiki_search` / `wiki_fetch` / `wiki_write` are no longer MCP tools.** On an install
  without a `tenants:` block they could only answer `tenant '(untenanted)' has no vault
  configured` — main has no vault, so the three tools were dead weight in every prompt
  and models kept reaching for them (including to fetch plain memory files, which
  `memory_recall` already serves). The wiki subsystem itself is untouched: the indexer,
  the daemon task, atlas and SilverBullet still serve any install that DOES configure a
  tenant vault; only the MCP exposure is gone. Bring it back by re-adding the three
  tool schemas and handlers to `engram-mcp.rs` when a host actually has a vault.

### memory-tidy: clear report, store-bound approvals

#### Fixed
- **`/memory-tidy` reports name the memories.** Cards and the final report name every
  file with its description and say what becomes what ("absorb X into Y"), in plain
  words; a pass that changed nothing says so. Expiry notices name the files too
  (they printed only a hash, so one pair expired three times unseen).
- **Approval gate is bound to its store.** Proposal ids hash the store slug, each
  proposal records `store`, and apply/`--approve`/`--reject` refuse another store's
  proposal. The skill reads proposals through the new `--show <id>` instead of a
  hard-coded queue path.
- **`--approve` only takes a pending proposal**: it used to move one from any state,
  so an expired proposal could be approved and applied.
- **Secret scan before Telegram.** `--show` runs `memory_scan_secret` on every file
  and on the proposed text (fails closed); flagged content is never summarized into
  the card.
- The skill runs the scripts with `~/.claude/vector/venv/bin/python`: plain `python3`
  lacks PyYAML and misreported `auto_curate.enabled: false`.
- The installed skill's step-by-step walkthrough, never committed, is now in the repo.

### Rust embedding server

#### Added
- **`engram-embed`**: a Rust drop-in for the local fastembed server on
  127.0.0.1:11435 (same nomic-embed-text-v1.5 model, same `/health`, `/api/embed`
  and `/v1/embeddings` JSON). Truncates at **2048 tokens** (`--max-length` /
  `ENGRAM_EMBED_MAX_LENGTH`): the Python server truncated at 8192 and one long
  memory body grew it to 11-12 GB, which OOM-killed the host on 2026-10-24.
  Vectors under the cutoff match the Python server at cosine 1.000000; memories
  longer than 2048 tokens get a different vector, so rebuild the vector index once
  after switching.

### migrate the legacy graph to the Rust native backend

#### Added
- **`engram-native-graph-sync --bootstrap-from-legacy`** seeds the native graph from
  the legacy Graphiti one **without calling a model**, where re-extracting a store
  on a local 8 GB GPU would take ~16 h. Check first that the legacy
  `fact_embedding`s are in the configured embedding space.
  - **Scoped:** it (and `--import-legacy-embeddings`) refuses unless the target is
    the `engram.env`-pinned store, failing closed with no pin. The legacy graph is
    one unscoped group built from that store.
  - **Verified:** a memory qualifies only if its file is byte-identical to one
    legacy episode (`Episodic.source_md`), and only that episode's facts are used,
    so an older ingested version never contributes.
  - **Redacted before writing:** facts are read out, redacted with the shared
    secret detector (text, entity names, relation name) and re-embedded from the
    redacted text in Rust; raw legacy facts never touch the native graph.
  - **History kept, never resurrected:** superseded facts (Graphiti
    `invalid_at`/`expired_at`) are imported with `valid_until`, so recall skips
    them; when a claim exists both live and superseded, the live copy wins.
  - **Atomic and resumable:** each memory's facts and commit marker are one
    transaction. An interrupted run leaves fact-less, unstamped nodes that the next
    run resumes; nodes carrying facts from elsewhere are left alone.

  Reference store (677 memories): 606 memories, 6,099 facts (106 redacted, 515
  historical) in ~30 s; the rest are left for the normal extracting sync.

#### Fixed
- **Legacy recall served superseded facts as current.** Graphiti never deletes a
  contradicted fact, it stamps `invalid_at`/`expired_at`; no legacy read query
  (Python fast leg, Rust fast/semantic/keyword legs) checked either, so every
  version of history was recalled at once (632 of 6,720 edges on the reference
  store). All now require both to be null.
- **Both recall hooks redact graph facts before injecting them.** Facts reach the
  model verbatim, and legacy graph facts never passed the save-time secret guard.
  The Python hook injects nothing if its redactor cannot be imported.
- **The Rust recall hook injected no graph facts.** It printed only facts attributed
  to a returned memory; the fast leg's facts are unattributed (`Output::facts`).
  Same section and per-session dedup as the Python hook now.
- **Imported legacy facts were invisible to the fast leg,** which read triples
  only. Imported facts keep their edge's entity names and match them exactly, as
  the legacy query matched `Entity.name`.
- **Legacy graph facts reached every project.** The legacy graph is one unscoped
  group built from the `engram.env`-pinned store; both the Python and Rust fast legs
  now serve its facts only to that store. Native facts are slug-scoped already.
- **Extraction timeout comes from `llama_cpp.timeout_seconds`,** not a fixed 90 s
  that a local model (~85 s per extraction) failed at random.

### API authentication

#### Security
- **Both local APIs require a token.** Every route on `engram-app` (:8787) except
  `/healthz`, and every route on `engram_api`/Atlas (:8765) except the page shell
  and `/login`, was unauthenticated, including config rewrites and memory
  create/delete. A loopback bind did not protect them from a browser tab
  (DNS rebinding). The token lives in `~/.claude/engram-api.token` (0600), created
  race-free by whichever server starts first; scripts use `Authorization: Bearer`,
  the browser gets an HttpOnly SameSite=Strict cookie from the `/login` POST form.
  The token is never accepted in a URL (history, proxy logs, Referer).
- **A config save that moves an endpoint drops that endpoint's `api_key`.** The
  writers preserved unmodelled keys, so repointing `llama_cpp.url`/`embed.url`
  sent the stored bearer token to the new host.
- **`/api/v1/recall?slug=` is validated.** It was joined straight into
  `projects/<slug>/memory`, so `../..` searched markdown anywhere on disk.
- **Atlas config backups and temp files are created 0600** instead of at the
  umask default, which left every credential world-readable.

### `update.sh`

#### Added
- **`update.sh`**, dry-run by default, `--apply` to act: a safe fast-forward pull, then
  `install.sh` with the daemon mode the box already uses. It restores
  `~/.claude/engram-local-overrides/`, rebuilds and restarts the Atlas and the Rust API
  when they are installed, and checks that the recall hook still injects memories. On
  failure it prints the rollback. Tested in `tests/test_update.sh`, isolated from the
  caller's real services.

### fix the 24/7 graph re-harvest loop (per-tenant ingest state)

The local model was being called around the clock. Root cause: the graph ingest's
on-disk state — the extraction cache, `insert_state.json` (the per-file "done" set)
and `sync_state.json` — was a single **flat** copy shared by every store, and
`graph_sync.py` invoked `memory_graph_insert.py` **without telling it which slug**
it had just extracted for. The inserter fell back to the `$HOME`-derived default
slug, looked for another store's `.md` under the wrong `MEM_DIR`, hit
`skip (no .md)`, never stamped "done", and the extractor re-harvested those memories
on the next cycle — forever. Only the one store that happened to match the default
(`-root`) ever completed; every tenant's memories churned the model endlessly
(measured: 2324 generation attempts for 113 distinct prompts, same ones re-sent
~24×, `insert_state.json` frozen for days).

#### Fixed

- **Per-slug ingest state** — new `graph/mg_state.py` scopes the extraction cache,
  `insert_state.json` and `sync_state.json` under `state/<slug>/`. `graph_sync.py`,
  `memory_graph_insert.py` and `graph_maint.py` all resolve them from the active
  slug, so each store tracks its own "done" set and a memory is extracted once.
- **Slug propagation** — `graph_sync.py` now passes `--slug` (and `CLAUDE_MEMORY_SLUG`)
  to the insert child, so the inserter's `MEM_DIR` and state match the store that
  was extracted. This was the actual root cause; the scoping made it correct and
  collision-free (two tenants with a same-named file no longer share one "done").
- **One-time migration** — `graph_sync.py --migrate-state` (also run lazily, flock-
  guarded + idempotent) splits any legacy flat state into per-slug dirs, assigning
  each done file to the store it was inserted from (sha-disambiguated) so files
  already in the graph are not re-inserted (which would duplicate episodes).
- `tests/test_graph_ingest_scope.py` — pins per-slug path scoping, slug resolution,
  and the migration split/disambiguation/idempotency (no graphiti/Neo4j needed).

Side note unchanged here: the `:8090` generation server flaps up/down; while it is
down, extraction cannot make progress (clean "nothing extracted"), and when it is
up each store now ingests once and goes quiet.

### atlas tenant awareness + per-tenant Wiki link

atlas knew nothing about tenants: the Scope selector listed raw project slugs with no
hint of which tenant owned them, there was no view of a tenant's collections/group/
vault, and the per-tenant SilverBullet vaults were unreachable from the dashboard.

#### Added

- **`GET /api/atlas/tenants`** (`atlas_api.py`) — the configured tenants and, for each,
  the stores (slugs) it owns, its Qdrant collections, Graphiti group, vault, memory
  count, and its SilverBullet URL (`wiki-<name>.<suffix>`). Non-fatal import of
  `engram_tenant.py` (mirroring the audit loader); degrades to an untenanted payload so
  atlas stays usable with no `tenants:` block. The Rust API is single-tenant per process
  and lists no tenants, so this is Python-only.
- **Atlas "Tenants" tab** — one card per tenant (collections, graph group, vault, slugs,
  count) with an "Open wiki" link.
- **Scope selector grouped by tenant** — projects nest under their owning tenant
  (`<optgroup>`), with a trailing "Unassigned" group; untenanted installs keep the flat
  list. Each project in `/api/atlas/projects` and every snapshot now carries a `tenant`
  field.
- **Per-tenant "Wiki" nav link** — opens the selected tenant's SilverBullet vault in a
  new tab (a separate origin with its own login — a link, not an embed); falls back to
  the Tenants view when no tenant is resolvable from the current scope.
- **`ui.wiki_host_suffix`** config key (default `home.arpa`, matches install's
  `SB_HOST_SUFFIX`) — documented in `engram.yaml.example` and `CONFIG.md`.
- `tests/test_atlas_tenants.py` — pins the tenant-model contract the tab reads and the
  wiki-URL shape.

### LLM call audit + atlas "LLM Calls" tab

There was no record of what engram sent to the generation model, so a loop (the same
prompt re-sent over and over) was invisible. This adds a content-free audit of every
generation call and a UI tab that streams them and flags exact repeats.

#### Added

- **`bin/engram_llm_audit.py`** — append-only JSONL at `~/.claude/logs/llm_events.jsonl`,
  one line per generation *attempt*: `proc`, `backend`, `model`, `role`, `kind`
  (generation|health), `call_id`/`attempt`, `chars`, `ms`, `outcome`, and a **keyed
  HMAC digest** of the prompt (`~/.config/engram/llm_audit.key`, mode 600) — a repeat is
  detectable without storing any prompt text (the log is global across tenants). Writes
  are best-effort (never raise into a generation), multi-process-safe (lock-before-open
  rotation at 16 MB → `.1`, backward `tail`). `detect_loops()` flags identical
  `(digest,model,role,proc)` groups, excluding health probes.
- **Instrumentation (generation only, Python):** the `engram_llm.py` backends
  (`_llamacpp_generate`, `_ollama_generate`, `_claude_generate` per retry, `_ccg_generate`
  preflight), the native `ollama_stream` path in `memory_distill_verified.py`, and the
  Graphiti `chat.completions.create` wrapper in `mg_config.py` (now installed always, for
  logging; reasoning-injection stays conditional).
- **`GET /api/atlas/llm`** (`atlas_api.py`) — recent events + flagged loops; non-fatal
  import, schema-versioned, `limit` capped, degrades to "unavailable".
- **Atlas "LLM Calls" tab** — header metrics (gen calls / 5 min, distinct prompts, repeat
  ratio), a Possible-loops panel (exact-repeat detector; health excluded), and a recent-
  calls table polling every 5 s.
- `tests/test_llm_audit.py`; `tests/run_all.sh` points `ENGRAM_LOG_DIR` at a throwaway dir
  so the suite never pollutes the real audit log.

Reviewed by codex (APPROVE-WITH-CHANGES; all points folded in).

### one recall path (stop the duplicate embedding calls)

Recall was exposed by three MCP servers at once — `engram-graph` (Graphiti+vector+
keyword), `engram-vector` (vector/fused) and `engram-rust` (the Rust hybrid). The
two Python servers each ran their OWN legs, and `engram-graph`'s recall embedded the
query **twice per call** (its graph leg and its in-process Qdrant leg each called the
embedding model on the same text). On a local llama/bge-m3 endpoint that showed up as
every recall hitting the model in duplicate.

#### Changed

- **`engram-rust` is now the single recall path.** `memory_recall` /
  `memory_recall_hybrid` are served only by the Rust `engram-mcp` server, which embeds
  the query once and degrades to keyword+vector when no graph is installed.
- **`engram-graph` no longer exposes recall.** Removed `memory_recall` /
  `memory_recall_hybrid` (and the now-dead `_recall_hybrid` / `_graph_ranked`). Keeps
  its graph-native tools: `memory_search_facts`, `memory_neighbors`, `memory_stats`.
- **`engram-vector` no longer exposes recall.** Removed `memory_vector_recall` and
  `memory_recall_fused`. Keeps raw inspection: `memory_vector_search`,
  `memory_vector_stats`.
- **`bin/memory_recall.py` (TUI/CLI) embeds once.** When the graphiti graph leg runs,
  the redundant Qdrant vector leg is skipped — mirroring the Rust compat path. Fast
  mode (no graph leg) still runs the vector leg. Verified: non-fast recall went from 2
  embedding calls to 1; fast stays at 1.
- `install.sh` no longer adds `qdrant-client` to the graph venv (graph recall is gone),
  and docs (README/CONFIG/ARCHITECTURE/engram.yaml.example/vector docs) point recall at
  `engram-rust`.

### shared web authentication (atlas + SilverBullet)

engram's own binaries have no auth and need none — the API (127.0.0.1:8787), CLI,
MCP and daemon are loopback/local. But the atlas dashboard is published through
the Traefik gateway at `engram.home.arpa` with NO auth, and its config editor can
rewrite engram.yaml — so over the LAN it was open. This adds one web credential,
shared with the SilverBullet editors, enforced only at the web layer.

#### Added — `install.sh --web-auth`

- One `user:password`, provided once or generated, written to
  `~/.config/engram/silverbullet.env` (mode 600) and applied to two sinks:
  a Traefik `engram-auth` basicAuth middleware on the atlas router (the auth
  engram lacked), and every `SB_USER_*` (SilverBullet's own login), so a single
  credential logs into both with no double prompt.
- **Web only**: all at the gateway and the web apps; the loopback API, CLI, MCP
  and daemon are untouched by design, and a test asserts no request-auth gate is
  ever added to engram-app.
- `silverbullet/engram-web-auth.example.yml`, a CONFIG.md section, and
  `tests/test_web_auth.sh`.

#### Reviewed by codex; blockers fixed

- **Missing gateway mount** — the gateway mounts individual files, not the parent
  dir, so a separate htpasswd would be invisible in the traefik container. The
  middleware now carries the bcrypt hash INLINE (`users:`), like the gateway's
  hermes router — no new mount.
- **Fail-open reporting** — if the gateway can't be secured (dir unwritable, no
  engram router, a commented tls.yml with no ruamel), it now says
  "WEB AUTH INCOMPLETE: atlas is NOT protected" and returns non-zero, instead of
  implying success.
- **Rotation not applied** — re-running `--web-auth` now force-recreates any
  running SilverBullet instances so the new SB_USER takes effect.
- **Secret handling** — the plaintext env is written via `mktemp` under
  `umask 077` and renamed, so it is never briefly world-readable.
- **Atomic gateway updates** — the middleware file and the tls.yml patch are
  written to a sibling temp and renamed; the router patch requires a successful
  backup first and refuses a lossy rewrite of a commented file (prefers ruamel,
  else prints the exact lines to add).

#### Honest limitations (documented, not papered over)

Shared credentials, not SSO — no shared session, and Traefik basicAuth has no
lockout (SilverBullet's own login does). `SB_USER` is visible via `docker
inspect` to anyone with Docker/root access, inherent to basicAuth. No engram-app
code change — web auth lives entirely at the gateway and the web apps.

### SilverBullet: browser editor over the vaults

The vaults are plain markdown on a headless server, which is why "edit remotely"
kept needing a sync bridge (Obsidian is local-first; Obsidian Sync can't reach a
headless box). SilverBullet inverts that — a server-first editor that serves the
directory over the browser — so it edits the SAME files engram indexes, no sync
layer. engram stays the indexer and the agents' writer; SilverBullet is the
human's editor, and the loop closes: write a runbook in the browser, an agent
recalls it and files a finding into `_agent/`, you review that in the browser.

#### Added

- **`silverbullet/`** — a compose file (one service per tenant, each mounting
  ONLY its own vault; loopback-bound; work tenants `SB_READ_ONLY`), a Traefik
  dynamic-config reference, and a README.
- **`install.sh --silverbullet`** — pulls the image, generates per-tenant
  `SB_USER` credentials into `~/.config/engram/silverbullet.env` (mode 600) and
  the Traefik routes (`wiki-<tenant>.home.arpa`, TLS, tailnet-only), and brings
  up the selected instances.
- `ARCHITECTURE.md` §4d-bis and a `CONFIG.md` section.

#### Verified empirically against a live SilverBullet container

- SilverBullet edits plain `.md` in place — files seeded on disk by engram/agents
  are served unchanged, and pages created in the editor land as plain `.md`.
- The ONLY file it writes into a space is `.silverbullet.auth.json`, a **dotfile**
  the wiki walker already skips — confirmed in the real indexer (it indexed the
  human page and the agent's `_agent/` note, not the auth file). No `SKIP_DIRS`
  change was needed; a test pins the property, and the backup now excludes it.
- Mount-layer isolation: a tenant's container sees only `/data` (its vault);
  `/vaults` does not exist inside it, so another identity is structurally
  unreachable — the per-tenant boundary holding one level lower than the DB
  filters.

#### Posture

Tailnet-only (loopback + Traefik over Tailscale, no public entrypoint, no
funnel); work vaults read-only by default (an editor-layer control, not a
filesystem lock); auth via SilverBullet's own `SB_USER`. Off unless
`--silverbullet` is passed. The Rust/engram pipeline is untouched beyond the
one-line walker test and the backup exclude.

### encrypted off-host backups (Backblaze B2 / any S3)

The source-of-truth data — the `.md` memory stores (~4 MB) and the Obsidian
vaults — had no off-host copy. This adds a daily, encrypted, retained backup of
exactly that authoritative set; the Qdrant/Neo4j indexes are left out because
they rebuild from it.

#### Added

- **`bin/engram_backup.py`** — a restic wrapper, operator-runnable and
  daemon-called (the graph_sync.py shape). Subcommands `init` / `backup` /
  `snapshots` / `restore` / `check` / `status`. restic was chosen for one
  property above all: **client-side AES-256, always on** — the restore set
  includes `graph/.env`, so the store must never see plaintext — plus
  content-addressed dedup (a daily snapshot of an unchanged 4 MB set is nearly
  free), retention, and integrity checking.
- **A `backup` daemon task**, daily (86400s), beside `maintenance`. No-ops with
  one log line when disabled or when the password is absent; returns `False`
  (deferred, not stamped) on a transient failure so it retries next tick rather
  than waiting a full day. Its periodic `check` timer lives in the script's own
  state file, NOT the daemon state, because `tick()` rewrites the daemon state
  wholesale and would clobber a key written from inside a task.
- **`backup:` block** in `engram.yaml` (non-secret knobs only) and
  `./install.sh --backup` provisioning: ensures restic, prompts for
  bucket/endpoint/keys, generates and prints the restic password once if none is
  given, and inits the repo.

#### Security properties, asserted by the round-trip test

`tests/test_backup_roundtrip.sh` (skips when restic is absent) seeds two memory
stores and a vault, backs up, deletes the source, restores to a staging dir, and
checks: the `.md`, vault and `graph/.env` files come back byte-for-byte;
`.obsidian/` and `.trash/` are excluded; the plaintext is **not findable in the
repo** (encryption is really in effect); and the restic password appears in
neither the log nor `engram.yaml`.

- **Secrets never touch `engram.yaml`.** The restic password and S3 keys live in
  `~/.config/engram/daemon.env` (mode 600), added to the installer's PRESERVED
  grep so a re-install keeps them. The restic env is built for the child process
  only — the daemon's own environment never carries it.
- **Restore never clobbers live data** — it stages into a directory for the
  operator to review and move deliberately.

#### Scope

Memories + vaults + `engram.yaml` + `graph/.env`. Transcripts (`*.jsonl`) and
the rebuildable indexes are excluded. One whole-system repo. Daemon-only — the
Rust workspace is untouched. Off by default; dormant until an operator provides a
bucket.

### the Obsidian wiki corpus (stages 3-6)

A second corpus over a different shape of document, and the half of the feature
the tenancy work existed to make safe.

#### Added

- **`engram-wiki` crate** — walk, parse, chunk. All pure: `walk` reads a
  directory, everything else transforms strings, so the chunker is unit-tested
  without a vault, a Qdrant or an embedding endpoint.
  - Recursive walk skipping `.obsidian` (the app's own state), `.trash`
    (indexing it would resurrect deleted pages in recall), `.git` and dotfiles.
  - Frontmatter (`title`, `aliases`, `tags`, inline and block lists), inline
    `#tags`, and all four wikilink forms: `[[Page]]`, `[[Page|alias]]`,
    `[[Page#Heading]]`, `![[Embed]]`.
  - Link resolution by Obsidian's rule — filename anywhere in the vault,
    shortest path winning — which needs a vault-wide index, not a path join.
  - **Code-fence awareness.** A technical wiki is full of `# comment` inside
    shell blocks; treating those as headings splits a page at every comment in
    every snippet and moves the boundaries whenever a sample is edited.
  - Heading-aware chunking, ~400 tokens with ~60 of overlap, splitting long
    sections on paragraph boundaries and never mid-character.
  - **Every chunk carries its breadcrumb into the embedding.** A chunk is
    retrieved alone, so "restart the broker and clear the queue" is
    indistinguishable between four runbooks without `Runbooks > RabbitMQ >
    Failover` in front of it. This matters more than the chunk size does.
  - An H1 repeating the page name is collapsed, since Obsidian pages routinely
    do that and `RabbitMQ > RabbitMQ > Queues` spends tokens saying nothing.
  - `CHUNKER_VERSION`, folded into the freshness hash, so a boundary change
    invalidates stored chunks instead of leaving documents looking current.
- **`engram-wiki-index`** — per-tenant, per-document freshness
  (`space · chunker version · content`), redaction before the embedding call,
  and a prune pass for documents that left the vault.
  - **Writes new chunks before trimming old ones.** An edit that shortens a page
    leaves orphan tail chunks — text no longer in the document but still
    answering queries — and deleting first would blank the page from recall for
    the duration of the re-embed. Write-then-trim is monotonic.
- **`wiki_search` / `wiki_fetch` / `wiki_write` MCP tools.** Search locates a
  section; fetch returns the surrounding document within a budget, which is the
  half that makes the feature useful — a truncated fragment is what the memory
  path already gives for a long document.
- **`engram_retrieval::rank`** over a new `Indexable` trait, so wiki chunks reuse
  BM25 rather than getting a second, subtly different implementation. `Memory`
  implements it; the memory path is unchanged.
- **A `wiki` daemon task**, per tenant rather than per store: a vault belongs to
  an identity, and several of a tenant's stores would each trigger a full
  re-walk of the same vault.

#### Isolation

Wiki recall is a SEPARATE entry point from `recall`, not a leg inside it. Fusing
them would let a 40-chunk page outvote every memory in the store, and the prompt
hook injects from `recall` on every prompt. Wiki is retrieved when asked for.

Agent writes carry four independent guards: containment (the path must resolve
inside the vault, symlinks and `..` included), subtree confinement (and inside
`agent_subtree`, so curated pages cannot be touched), `.md`-only (a sync client
propagates whatever is in the vault), and redaction before the bytes hit disk —
not merely before indexing, because a credential in a synced vault has left the
box whatever the index holds. Writes are temp-file + fsync + rename, so Obsidian
never renders a half-written page.

#### Fixed — found by running it

- **The MCP server refused to start for a tenant owning several stores.** It
  resolved the identity AND a default store up front, so a tenant whose stores
  did not match the launch directory got no server at all — making `wiki_search`
  unavailable because `memory_recall` could not have picked a default. The store
  is now resolved by the tools that need one; a slug failure surfaces only there.
- **A missing collection read as a transport failure.** A first-ever `--dry-run`
  died on Qdrant's 404, and the leg status reported "this vault has not been
  indexed yet" as `HTTP status client error`. A collection that does not exist
  holds no chunks.
- **An unconfigured vault returned empty results with puzzling leg statuses**
  rather than saying so; a setup step and a search that found nothing looked
  identical to a caller.

#### Deployed

Four vaults at `/vaults/<tenant>` (`homelab`, `mjsv`, `bbhost`, `dseclab`), each
with `Notes/`, `Runbooks/`, an agent-writable `_agent/`, and a README describing
the layout and the isolation guarantee. Verified end to end: an agent filed a
finding, the incremental pass indexed only that document, search returned it as
the top hit, a canary planted in one vault was unreachable from another, and a
credential written by an agent reached disk redacted.

### multi-tenant agent identities (stage 3: deployment)

Applied to the live install: four identities (`bbhost`, `dseclab`, `mjsv`,
`homelab`), 13 stores, migrated and verified.

#### Changed — the identity follows the store

The stage 1 rule, "declaring a tenant makes `--tenant` required on every binary",
was right about safety and wrong about where the boundary is. Deploying it
revealed three call sites it cannot work at:

- the prompt hook and the MCP server are registered ONCE in `settings.json`, so a
  fixed `--tenant` serves one of four identities;
- `memory_lib.sh` fires `engram-index --slug <slug>` backgrounded with its output
  discarded, so the refusal surfaced as memories silently no longer being indexed.

So the rule is now: **where a store can be named, the identity is determined.** The
slug→tenant mapping is operator-declared and total, so naming a store has exactly
one right answer and no way to pick wrongly. `--tenant` is needed only where no
store can be determined, and cross-checks when both are given. A store no tenant
claims is still refused rather than adopted, and there is still no default *tenant*
when none can be derived.

#### Fixed — found by deploying it

- **`--group` to an old recall script corrupted the query**, rather than being
  ignored: its parser folded the flag's value into the search text, so "qdrant
  embedding space" became "qdrant embedding space canonical". Results still came
  back, for a polluted query, with visibly different ranking. The legacy path now
  sends no `--group` at all; a named tenant does, and the reply must echo the group
  it filtered on or the leg is refused. The regression test asserts the child's
  argv, because every fixture implements the new parser and none could see it.
- **`memory_graph_recall.py` imported `engram_tenant` before `mg_config` had set
  `sys.path`**, so the Graphiti child died with `ModuleNotFoundError` under a named
  tenant. The script now resolves its own module path instead of depending on
  import order.
- **`/api/v1/index/status` and `/api/v1/recall` disagreed** about which identity the
  server served: one resolved the tenant directly and refused on a tenanted
  install while the other derived it and worked. One process, two answers.
- **The engram-api unit sets no `HOME`**, so the environment-derived store was `-`
  (the slugification of `/`). A service has no project directory to derive an
  identity from; `install.sh` now writes `ENGRAM_TENANT` into `daemon.env` when a
  tenant owns the install's slug, and the live unit carries a drop-in.
- **`graph_sync.py` read one store from the environment and `graph_sync`/the
  wrapper dropped the scope**, so insert, export and reconcile all operated on
  whichever store `$HOME` named and reported success for the rest. All three are
  now per-tenant, with `--slug`/`--tenant` forwarded through
  `engram-graph-sync`.

- **The per-prompt budget starved the leg that was already finished.** The hook
  wraps the whole recall in `recall.inject.timeout_ms`, so a queued embedding
  request consumed the entire 2.5s and the prompt got NOTHING — discarding a BM25
  result computed in ~66ms from markdown on disk. This went from rare to routine
  with tenancy: the daemon now indexes one store per tenant, so the embedding
  endpoint sees far more load than when it owned a single store. Every prompt
  timed out at exactly 2.515s with zero results while a direct embedding call
  took 0.6s. The vector leg now gets its own deadline — a fraction of the prompt
  budget — so recall degrades to keyword + graph instead of to silence, and says
  so in the leg status.

#### Migration result

- 71 Qdrant points copied to `engram_memory__homelab`, verified; source collection
  left intact, plus a Qdrant snapshot taken beforehand.
- 955 Graphiti nodes and 899 relationships relabelled `canonical` → `homelab`. A
  relabel rather than a re-insert because all of it derived from one store — the
  re-insert path remains as the refusal branch, verified by planting a colliding
  filename in two tenants' stores against the live graph.
- 5,239 pre-tenancy native nodes (no `slug`, no `tenant`) left in place, behind
  `--purge-native`. They are unreachable by every current query.
- All 12 cross-tenant store pairings refused; the hook injects each identity's own
  memories, derived from the session's project directory.

#### Note

With `graph.backend: graphiti_compat` the keyword and vector legs are disabled by
design, so a tenant whose Graphiti group is not yet populated returns NO results
from `engram-recall` until its graph is synced. Before tenancy those queries hit
the shared group and returned another project's data, so this is the leak closing
rather than a regression — but the three new tenants need an index build (the
daemon now does this per tenant). The prompt hook is unaffected: it uses fast mode,
which runs BM25 over the markdown store.

### multi-tenant agent identities (stage 2: migration)

`engram-tenant-migrate` moves a pre-tenancy install onto tenants. Dry run by
default; refuses rather than guesses.

#### What it does, and why each step differs

- **Qdrant** points are COPIED into the tenant's collection with their vectors
  carried across verbatim, not re-embedded. Re-embedding 71 points is cheap, but
  it is also how an index quietly changes meaning: the vectors came from whatever
  model was configured when they were written, and the job is to move them, not
  reinterpret them. Point ids are a uuid5 of `slug::file`, so a re-run upserts
  rather than duplicating, and the source collection is left intact for the
  operator to drop once recall is verified.
- **Graphiti** data is RELABELLED to the tenant's group — but only once exactly
  one tenant is shown to own the group's episodes. `Episodic` records a bare
  filename and no slug, so attribution is "which owned store holds a file by
  this name": one holder is normal, zero is a deleted memory, and two is
  undecidable. Entity nodes are shared across episodes, so an entity named by two
  identities is ONE node with ONE group that no update can divide — the tool
  refuses and points at a per-tenant re-insert from `graph/extractions/`.
- **Pre-tenancy native nodes** are DELETED, behind `--purge-native`. They carry
  neither `slug` nor `tenant`, and every native statement now requires both, so
  no query can reach them. The markdown store is authoritative; `--rebuild`
  regenerates the index.

#### Corrected from the stage 1 notes

The earlier changelog said the Graphiti migration had to be a re-insert because
entity nodes are shared. That reasoning holds in general and does not apply to
this install: all 884 entities, 71 episodes and 899 relationships sit in
`canonical` and all derive from a single store, so there is nothing to split and
a relabel is exact and free. The re-insert path is still implemented as the
refusal branch, for the case where a group genuinely spans identities.

#### Guards

- Refuses while any store on disk belongs to no tenant, and names them. A store
  no tenant owns has no collection to be written to, and adopting it into
  whichever tenant happens to be running would put one identity's memories inside
  another's boundary.
- Reports slugs declared in the config with no store on disk, which otherwise
  look like a tenant that simply has no memories yet.
- Verifies the destination point count against the source before reporting
  success, while the source is still intact.
- Migration Cypher is exempt from the per-statement tenant check — crossing
  groups is its purpose — so it carries a POSITIVE requirement instead: a test
  asserts no migration statement selects its rows by nothing, and that anything
  writing a group binds the group it writes. An exemption that only subtracts a
  check is how the earlier carve-out hid a live leak.

### multi-tenant agent identities (stage 1)

Groundwork for a multi-tenant Obsidian wiki corpus. This stage adds the tenant
model and its enforcement, and in doing so closes a cross-tenant leak that was
already live.

#### Fixed — the graph leg crossed projects

- **Graphiti had no partition at all.** Every memory in every store was inserted
  with the single literal `group_id = "canonical"` (`graph/mg_config.py`), and
  `graph/memory_graph_recall.py` filtered by neither group nor slug. With 11
  populated stores sharing that group, a recall run from one project could return
  another project's facts. The group is now resolved per identity on both the
  read and write paths, and the 1-hop `LINKS_TO` neighbour query scopes BOTH ends
  of the hop — scoping only one would leak a neighbour's name through an edge.
- **The test that should have caught it had a carve-out that exempted it.** The
  Cypher scope guard in `crates/engram-graph` skipped any statement not
  containing `Engram`, commented "scoped by Graphiti itself" — which was false.
  Removed, and the guard is now per-PATTERN rather than per-statement.
- **`EngramEntity` nodes were global.** `MERGE (e:EngramEntity {name: name})`
  carried no slug, so entity nodes were shared across every store and identity.
  The old guard passed it because the surrounding statement mentioned `$slug`
  somewhere. Nothing read those nodes, so it never surfaced — it would have the
  moment anything traversed `MENTIONS` or `SUBJECT`. Found by the new guard.
- **`--only` swallowed the next flag's value** in `memory_graph_insert.py`: it
  collected every non-`--` argument after `--only`, so `--only a.md --tenant work`
  asked for a memory named "work" and reported nothing to insert.
- **`memory_graph_recall.py` folded flag values into the search query.** Its
  parser rebuilt the query from every argument not starting with `--`, excluding
  only `--k`'s value by a string comparison. Any other flag's value joined the
  query text. Now parsed properly, with value-taking flags declared.

#### Added — tenants

- **`engram-tenant` crate and `bin/engram_tenant.py`**, the two halves of one
  model, pinned against each other by `tests/test_tenant_parity.py` — the same
  treatment the embedding fingerprint gets, for the same reason: Python writes
  the indexes and Rust reads them, and a disagreement is not an error but an
  index that looks empty.
- **A `tenants:` block** in `engram.yaml` mapping an identity to the memory
  stores it owns and the vault it reads. An absent block means tenancy is off and
  behaviour is unchanged — the upgrade path. Declaring even one tenant makes
  `--tenant` required on every binary, including when only one exists.
- **Isolation in the type system.** The configuration is a single shared file, so
  every process holds every vault path; discipline is not enough. A `Tenant` is
  the only thing that can name a collection, a graph group or a vault path, and
  a `GraphScope` — obtainable only from a `Tenant`, and refused for a slug it
  does not own — is required by every graph call. Omitting the scope is a compile
  error rather than a silent cross-tenant read.
- **A collection per tenant** (`engram_memory__<name>`, `engram_wiki__<name>`)
  rather than one collection plus a mandatory filter, so a cross-tenant read
  requires naming the other collection. `QdrantClient::from_config` is gone;
  there is no constructor that picks a collection by itself.
- **Vault containment**, canonicalized before the check so a symlink pointing at
  another tenant's vault is refused — a leak below the level any database filter
  can see. Agent writes are confined again, to `agent_subtree`.
- **`--tenant` on every binary**, and a per-tenant daemon loop with per-tenant
  error isolation, so one identity's unreachable backend does not stop the others.

#### Changed — breaking

- **`graph.backend: native` indexes need a rebuild**: node identity now includes
  the tenant.
- **Moving existing stores into tenants requires a migration.** Qdrant points
  must be reindexed into the per-tenant collection and Graphiti episodes
  re-inserted under the new group — re-inserted, not relabelled, because Graphiti
  `Entity` nodes are shared across episodes and no `SET` can split one. Cached
  extractions in `graph/extractions/` mean this costs no LLM calls.
- **`engram-vector-search --space` is now required.** It was optional, which made
  searching without pinning an embedding space the shorter command — and that
  returns confident nonsense rather than an error.
- **`QdrantClient::search` takes a `Scope`** instead of two `Option`s. The space
  is no longer expressible as absent; it was an `Option` that one call site
  happened to fill in, which is a guarantee resting on a call site.

#### Known limitations

- The legacy keyword leg rides Graphiti's `edge_name_and_fact` fulltext index,
  which cannot be partitioned — it ranks across every group and applies its limit
  before any group filter. The leg over-fetches 20× and filters, bounding the
  problem without solving it: a tenant holding under ~1/20th of the indexed edges
  can still be crowded out. The other legs do not share the defect, so recall
  degrades rather than leaking.
- `engram-app` serves one identity per process, from `--tenant` at startup. An
  operator wanting to inspect two tenants runs two instances or uses the CLI; a
  per-request tenant parameter would turn a loopback dashboard into a way to read
  any identity's memories over HTTP.

#### Found by running it, not by testing it

Passing `--group` to the *installed* (older) `memory_graph_recall.py` did not get
ignored as assumed — its parser folded the value into the query, so a search for
"qdrant embedding space" became a search for "qdrant embedding space canonical".
Recall still returned results, for a polluted query, on every install that had not
refreshed its scripts. The legacy path now sends no `--group` at all (a new script
defaults to that group anyway); a named tenant does send it, and there the reply
must echo the group it filtered on or the leg is refused. No unit test could have
caught this — every fixture implements the new parser — so the regression test
asserts the child's argv rather than its records.

### PR #34 stabilization (Rust foundation + Graphiti compatibility)

Remediation of the PR #34 review. The theme: the Rust layer was written against one
host — running as root, loopback Neo4j, unauthenticated Qdrant, one embedding
endpoint — and everything that was true there and false elsewhere was hard-coded.

#### Fixed — portability
- **One resolver for config, home, graph dir and slug** (new `engram-paths` crate).
  Twenty-odd sites hard-coded `/root/.claude` or the `-root` memory slug, so any
  other user silently got the wrong config, graph environment and an *empty* memory
  store — indistinguishable from a store with no matches. Precedence mirrors
  `bin/memory_recall.py::resolve_slug` exactly, so the Python writer and the Rust
  reader can never disagree about which store they mean. CI asserts no shipped
  binary contains either literal.
- **A missing `graph:` block now defaults to `graphiti_compat`,** on the read *and*
  write sides. It defaulted to `native` in Rust, and the installer never adds the
  block, so upgrading silently moved users off their populated Graphiti index.
- **`ENGRAM_GRAPH_BACKEND` is honoured by the daemon,** not only by recall. The
  reader and the scheduled writer could target different indexes.
- **The installer migrates the recall hook instead of appending it.** An install
  that registered the Python hook and later gained the Rust binary ran *both*, with
  separate dedup state. `replace_hook` removes the sibling in one atomic rewrite.
- **Rust indexing is gated to providers it implements.** `engram-index` speaks only
  OpenAI-compatible `/v1/embeddings`, but the daemon and save hook preferred it
  whenever the binary existed — so Ollama and FastEmbed installs had indexing routed
  to a binary that cannot do it. Those configurations stay on the Python path.

#### Fixed — correctness
- **Obsolete native triples are actually retired.** The predicate used Cypher's
  *string* `CONTAINS` against a list, which evaluates to `null`, so nothing was ever
  selected for retirement. Every Cypher statement now lives in a named constant with
  tests asserting its shape.
- **Native graph identity includes the store slug.** Nodes were keyed on bare
  filename, which is unique only *within* a store, so two projects sharing a
  filename merged. Requires a native rebuild.
- **Past states stop being presented as current.** Triples marked `formerly` were
  stored active with no `valid_until`, and no recall predicate read `temporal`. The
  tense heuristic also scanned the whole memory body, so one historical sentence
  retired every claim in that memory; it now reads the triple. Supersession
  identifies the prior claim by the superseded *object*.
- **Native sync no longer marks an incomplete memory current.** The SHA was
  stamped before extraction, embeddings and triples had committed, and embedding
  failures were discarded — a transient outage produced a permanently incomplete
  index that nothing revisited. The commit marker is now the last write and is
  cleared when a generation opens, so failed memories stay retryable. This is not
  full transactionality: the individual writes are still separate, and recall can
  see partially replaced facts between a failure and its retry. See *Known
  limitations*.
- **Deleted and renamed memories are pruned** from the native graph.
- **Nested `metadata.type` frontmatter is parsed.** The reader skipped indented
  lines, so every memory was typed `reference` and Qdrant type filters were wrong
  for the whole store.
- **Embedding space is part of index freshness.** Switching to a different model of
  the same dimension left every stored vector looking current; `query_prefix` and
  `document_prefix` are now applied (query side on recall, document side on index)
  instead of being parsed and ignored.
- **A configured embedding provider never falls back.** A dead llama-server used to
  answer from CPU FastEmbed — a different model in a different dimension — with no
  error anywhere. Dimension mismatches are now an error at the call site.
- **Config saves are serialized.** The revision check, validate and rename were not
  atomic as a group; writes used a fixed temp path and second-granularity backups.
  Now: an exclusive lock, a revision re-check under it, unique private temp and
  backup files, preserved mode, fsync of file and directory.

#### Fixed — safety
- **Credentials are carried and never serialized.** `llama_cpp.api_key`,
  `embed.api_key`, `vector_store.api_key` and the Neo4j user/password were dropped
  by the Rust config model, so authenticated endpoints and Qdrant Cloud got
  unauthenticated requests. They are now modelled behind a `Secret` type that
  serializes as empty, so `/api/v1/config` and `/api/v1/status` cannot leak them.
- **One secret detector.** Rust used a one-line `key: value` regex, recompiled per
  memory, that matched none of the credential classes this fleet handles — bearer
  tokens, PEM keys, mnemonics, macaroons, WIF/xprv, vendor-prefixed tokens. The
  Python pattern is ported verbatim into `engram-secrets`, and both implementations
  are tested against one shared corpus. Native graph extraction, which sent raw
  memory bodies to the reasoning endpoint and to Neo4j with no redaction at all, now
  redacts first.
- **A stalled Graphiti can no longer hang a prompt.** It was a blocking
  `Command::output()` with no deadline, called from an async handler *and* from
  `UserPromptSubmit`. Now a `tokio` child with a bounded deadline, killed on expiry,
  with its stderr reported instead of discarded.
- **`local_enabled`** — the documented master kill-switch — is honoured by the Rust
  index and sync paths, which previously checked only `vector_store.enabled`.

#### Changed
- The recall hook runs in **fast mode** (local BM25 + vector + one graph fact
  query). The full path measures ~3.5s against a populated graph, past the 2.5s
  per-prompt budget, so a hook on it would inject nothing. `recall.timeout_ms`
  (default 15s) bounds the Graphiti child; `recall.inject.timeout_ms` (2.5s) remains
  the per-prompt budget.
- The hook now honours `recall.inject.enabled`, `k` and `max_facts` (all previously
  hard-coded) and expires session state after 7 days, matching the Python hook.
- Recall results carry **per-memory facts** again, instead of one flattened global
  list that lost all attribution.
- Failed graph legs report *why*. Native errors were swallowed with
  `unwrap_or_default()` and the leg still reported `ok`, so an auth or schema failure
  looked like a healthy empty result. A hit whose file is missing from the store is
  now reported too — that silence was how a wrong slug looked like "no memories".
- `/api/v1/config` serves the real file through the redactor, so the
  "Full configuration / Secrets redacted" panel is both.
- Remote Neo4j is supported via `graph.neo4j_http_url`; the old error promised an
  HTTPS endpoint no code path accepted. Plaintext HTTP to a non-loopback host is
  refused.
- Atlas: numeric config fields accept the strings a browser `<input type="number">`
  actually sends (editing `dim` or `timeout_seconds` used to 422 the save); the
  save-result and reindex-warning banners survive the reload that erased them; model
  health reports reachability only when a probe actually ran; the duplicated
  embedder catalog is served from the API.
- Documentation describes compatibility mode accurately: it disables the outer
  keyword/vector legs to preserve Graphiti's ordering, and is not hybrid fusion.
- Workspace crates declare Apache-2.0, matching `LICENSE`.

#### Removed
- `engram-graph-compat`, an unused second compatibility implementation that turned
  every failure into an empty success. The bounded spawn in `engram-hybrid` is the
  single path.

#### Testing
- `tests/run_all.sh` runs the whole suite (Rust + Python + shell); there was no
  single entry point before. GitHub Actions (`.github/workflows/ci.yml`) runs fmt,
  clippy `-D warnings`, `cargo test --locked`, the Python and shell suites, and the
  no-host-specific-defaults check. The repository previously had no CI.
- Rust tests: 11 → 73, covering path/slug precedence, the secret corpus, nested
  frontmatter, Cypher shape, embedding-space fingerprints, secret non-serialization,
  provider gating, temporal/supersession semantics, the Graphiti deadline, and
  ordered (not set-based) recall parity.
- The parity evaluator compares the **real** compatibility path in order. It
  previously compared a raw full-text query against native recall as `HashSet`s, so
  it measured set overlap and could pass while the ordering — the only thing
  compatibility mode exists to preserve — was wrong.

#### Fixed — second review pass

A follow-up review found that several of the fixes above were incomplete. What a
fix *looks* like and what it *does* are different claims, and these were the gap.

- **Every field sent off-box is redacted, not just the body.** `engram-index`
  scrubbed `body` and then interpolated `name` and `description` raw into the
  embedding request — and stored the raw description in the Qdrant payload. A
  secret in frontmatter crossed the boundary twice. The Python indexer did not
  redact at all.
- **The last unscoped native query is scoped.** `NATIVE_KEYWORD_LEGACY_INDEX` had
  no `slug` predicate and short-circuited the scoped path when it matched, so the
  cross-store leak that every other statement was fixed for stayed open through
  that one. The slug test now scans the source for statements touching `Engram*`
  labels instead of enumerating a hand-written list — which is how the omission
  survived in the first place.
- **A failed fact extraction fails.** A timeout, HTTP error or malformed JSON all
  collapsed into a heuristic facts-only result with zero triples, which the sync
  then stamped `current` — one blip of reasoning downtime silently erased a
  memory's triples and marked the result final.
- **Opening a sync generation clears the commit marker.** Moving the stamp to the
  end was not enough: an interrupted run left new content and new facts beside the
  *previous* generation's SHA, so reverting the file to that prior content made the
  freshness check match and the half-written generation was skipped forever.
- **Supersession reaches other memories.** It was restricted to prior claims in
  the same file, and a replacement almost never lives in the same file as the claim
  it replaces, so the common case did nothing.
- **Native sync is gated on reasoning *and* embeddings.** Checking only embeddings
  declared a `backend: claude`/`ollama` install eligible and then extracted against
  `llama_cpp.url` regardless.
- **URLs may not carry credentials.** `https://user:pass@host/v1` passed validation
  and was then published verbatim by `/api/v1/status` and the model editor, routing
  a password around the `Secret` type.
- **The config lock is owned by a token.** Breaking a stale lock by path alone
  raced with its own cure: the breaker could delete a *fresh* lock taken in the
  interim and put two writers in the critical section. The retry budget also gave
  up after one second against a thirty-second stale window.
- **The Python vector path got the fixes the Rust one did** — `document_prefix` and
  `query_prefix` are applied per side, and freshness includes the embedding-space
  fingerprint. These are the installs the provider gating deliberately *routes to
  Python*, so leaving them out undid the fix for everyone it applied to. The two
  fingerprint implementations are pinned equal by a literal asserted from both
  sides.

#### Fixed — third review pass

Two of the second-pass fixes were themselves wrong, and the review found a further
set. The pattern worth naming: three of these were *over-corrections* — a fix that
overshot the bug.

- **The config lock is a kernel lock (`flock`), not a lockfile convention.**
  O_EXCL-plus-stale-breaking raced with its own cure, and adding an owner token
  only narrowed the window — read-then-unlink is two syscalls with nothing
  atomic between them, in acquire and in `Drop` alike. `flock` has no such
  window: ownership lives in the kernel, release is automatic on crash (so the
  staleness heuristic is gone entirely), and the lockfile is never unlinked, so
  no process can delete a lock another process holds.
- **Supersession is ordered by the source file's mtime.** Three bounds were tried.
  Restricting to one file missed the common case; removing the bound let an
  extraction retire its own siblings (triples are written immediately before);
  and ordering by the node timestamps looked like the fix but was not — those are
  *ingestion* times, so whichever memory the sync reached first won and a
  supersession would silently fail depending on filename order. `source_mtime` is
  the operator's own ordering, stable across sync order and re-indexing. Because
  mtime is whole seconds, the filename breaks ties: a plain `<=` made ties
  symmetric, so two memories saved in one editor pass could each retire the
  other's claims. `source_mtime` is deliberately *not* part of the freshness hash
  (a `touch` must not cost a re-extraction), so a separate cheap write keeps it
  current on memories the freshness check skips — without it the key only ever
  landed on memories whose content changed, and every older node compared against
  zero.
- **The legacy-edge fulltext fast path is removed, not patched.** A Neo4j fulltext
  index cannot be partitioned: it ranked across every store and applied its limit
  *before* any slug filter, so other projects' edges crowded out this store's
  hits — and because one surviving hit short-circuited the scoped query, recall
  returned an under-filled result rather than the correct one. Over-fetching to
  compensate made it several times costlier without making it correct. Abandoned
  `EngramLegacyEdge` nodes from the old import are now deleted (batched and
  capped), since they otherwise sat in the index forever.
- **Removing it required two fixes to keep recall whole,** which the first attempt
  missed while claiming "nothing is lost": the legacy fact import no longer
  requires `fact_embedding IS NOT NULL` (the old edge cache carried unembedded
  facts, and those would have been lost outright), and the keyword query no longer
  hard-filters on a match in the memory's own text before examining its facts — a
  memory whose only match was in an extracted fact or triple, exactly what the
  graph adds over text search, was being discarded. `legacy_name` is searched too.
  The trade is that the keyword leg now scans each memory's facts and triples
  instead of pruning by memory text first, which costs more on a large store.
- **`--import-legacy-embeddings` is no longer gated on the model providers.** It
  runs pure Cypher, but the provider checks sat ahead of it, so the migration this
  release documents was unreachable on precisely the read-only native install that
  most needs it.
- **`embed()` applies no prefix unless asked.** Defaulting to the document side
  would have prefixed queries too — Graphiti's embedder and the reranker in
  `graph/mg_config.py` route passages and queries through one call, and
  `memory_ai.ollama_embed` discards its role argument. A wrong prefix is worse
  than none: it moves the query out of the index's space.
- **Provider resolution is case-insensitive, matching Python.** `provider: OpenAI`
  — a spelling nothing rejects — resolved to `llama_cpp` in Python and
  `fastembed` in Rust: two embedding spaces, two fingerprints, each engine
  treating the other's records as foreign.
- **The native-sync gate asks for `llama_cpp.url`, not for `backend`.** Requiring
  `backend: llama_cpp`/`openai` as well was simply wrong: `backend` selects the
  *Python pipeline's* generation backend, while the Rust sync has always built its
  reasoning client from `llama_cpp.url` directly. An ordinary `backend: ollama`
  install with an OpenAI-compatible endpoint alongside it was working, and that
  gate declared it unserviceable.
- **An unwritable native index is reported by the daemon, not rejected at config
  load.** A `validate()` check for it was added and then removed: `validate()`
  runs on every load, so it did not warn — it made the config unloadable for every
  Rust consumer, including read-only recall against an already-populated native
  index, the parity evaluator, and `ENGRAM_GRAPH_BACKEND=graphiti_compat`, which
  could no longer rescue the install because validation runs before the override is
  read. Wrong severity for a condition that only affects the nightly writer.
- **The memory `name` is redacted before reaching Neo4j.** It is frontmatter like
  the description, it is written by the upsert, and a remote Neo4j is now
  supported — so a credential there crossed the network.
- **The config lockfile is group/other-writable,** with the mode set explicitly
  after creation. It holds no content — all the state is the kernel's — and it is
  persistent, so a restrictive mode outlives its creator: after the config changes
  hands to a service user, that user can own the config and the directory and
  still not be able to open the old owner's lockfile. `OpenOptions::mode` alone
  did not fix this, because the usual `0022` umask turns `0666` into `0644`.
- **The daemon's provider gate compares the backend case-insensitively,** like the
  two implementations it mirrors. `backend: Ollama` resolved to Ollama in both and
  to FastEmbed in the gate.

#### Fixed — found by the non-root install test

The review asked for a clean install under an unprivileged user. It was worth it:
the portability work above was all correct, and two bugs it could not have caught
turned up immediately.

- **Recall worked out of the box again on a `--no-graph` install.** Two
  individually correct decisions combined into a broken one: `graphiti_compat` is
  the default so an upgraded install is never moved off its populated index, and a
  compat failure is fatal so recall can never silently reorder. On an install that
  never had the graph, that meant every query died with
  `ModuleNotFoundError: graphiti_core`. An absent Graphiti is not a failure to
  preserve ordering — there is no ordering to preserve — so it now degrades to
  local keyword + vector recall and says so in `legs`. An install that *has*
  Graphiti and then fails still fails closed. The signal is the **venv**, not the
  script: `install.sh` copies `graph/*.py` unconditionally and only builds
  `graph/venv` under `--graph`.
- **`--slug` accepts a value starting with `-`.** Every engram slug does (it is a
  path with the separators replaced), so clap read `--slug -home-alice` as a
  missing value followed by an unknown flag, and the documented invocation was
  unusable as typed.

#### Fixed — second Copilot review

The fresh review resolved 24 of its earlier findings and raised five more. All
five were real, and two of them were holes left by this remediation itself.

- **Recall filters Qdrant by embedding space, not only by slug.** The `space`
  payload was being written and never read back. Indexing is incremental, so a
  same-dimension model change leaves points from two spaces in one collection —
  and vectors from different models are not comparable, so scoring a new query
  against old points produces confident nonsense with nothing to signal it. Fixed
  on both the Rust and Python search paths, and in the Python near-duplicate
  finder, where a cosine across two models is not a similarity at all. Recall
  returns fewer results until a reindex completes, which is the right trade:
  incomplete beats wrongly ranked.
- **The daemon no longer runs a Graphiti export or reconcile under a native
  reader.** `engram-graph-sync` is a wrapper around `graph/graph_sync.py`, so both
  branches of those jobs wrote the legacy schema — and the condition was inverted,
  reaching for the wrapper precisely when the backend was `native`. The same split
  brain `task_graph` was fixed for, left in place on the other two jobs.
- **The Atlas fallback defaults a missing `graph:` block to `graphiti_compat`.** It
  fabricated `native`, so saving any unrelated setting through the fallback
  materialised a block that moved an upgraded install off its populated index —
  the bug the Rust default was changed to fix, reintroduced on the path taken when
  the Rust API is down.
- **The Atlas fallback rejects credential-bearing URLs,** like Rust's `endpoint()`.
  Accepting them only when the Rust API is down is worse than accepting them
  everywhere: the bypass appears exactly when nobody is looking.
- **The recall hook resolves its slug from the payload `cwd`,** as the Python hook
  always has, rather than from the hook process's own working directory — which is
  whatever the harness launched it in. The two resolved different stores, and a
  store that does not exist injects nothing, silently, with exit 0, looking exactly
  like "no relevant memories".

#### Fixed — found by deploying to a live host

- **`install.sh` refreshes the `engram-app` copy a systemd unit actually runs.**
  There are two parallel unit sets: the installer writes *user* units pointing at
  `~/.claude/rust`, but a host may run *system* units whose `ExecStart` names a
  path the installer has never written to. On the deployment that surfaced this,
  the install reported success, the binary landed, `systemctl restart` returned
  cleanly — and the API served a three-week-old build with nothing indicating it.
  With SELinux enforcing this is not a misconfiguration to correct: systemd cannot
  exec out of `/root/.claude` at all, so an enforcing host *must* run the API from
  a `bin_t` path. The installer now reads `ExecStart` from every engram unit it can
  find, refreshes any `engram-app` it names, runs `restorecon`, and reports what it
  touched. Only existing paths are refreshed — creating one would add a
  system-wide install to hosts that never asked for one.
- **Binding the API port fails with an explanation rather than a panic.** A busy
  port surfaced as `Os { code: 98 }` from `unwrap()`, which reads like a crash
  instead of "something else is already listening".
- **`test_daemon_stamp`'s compatibility check no longer depends on host state.** It
  asserted that `graph_sync.py` appeared in the command, so it passed for weeks and
  broke the moment a real install added the `engram-graph-sync` wrapper. It now
  covers both cases and asserts the invariant: the Graphiti path is used and the
  native writer is not.

#### Known limitations

Stated rather than silently carried:

- **Native fact replacement is not transactional.** Facts are replaced before
  embeddings are computed, and recall does not require a current commit marker, so
  a run that fails mid-way leaves recall able to see partially replaced facts until
  the retry succeeds. Pre-existing; a proper fix is staged writes with an atomic
  marker switch.
- **Rust and Python compute the Qdrant freshness SHA over different inputs** (the
  embedding input vs the raw file bytes), so switching an install between the two
  engines re-indexes the store once. Harmless, and arguably correct given the
  engines construct their embedding input differently.
- **Filenames and types are not redacted** before going to Qdrant: the filename is
  the record's identity, and redacting it would break lookup and pruning. A secret
  in a *filename* is not covered.
- **The embedding-space fingerprint can differ between Rust and Python for a
  config neither shares.** `memory_ai.load()` merges a default `llama_cpp.url`
  that Rust's config model does not have, so a config with no explicit endpoint
  fingerprints differently on each side. Left alone deliberately: for the two to
  collide they must write the same Qdrant collection, which requires
  `provider: llama_cpp` with a non-empty endpoint — and in that case Rust either
  reads the same explicit URL or refuses to load at all. Reachable only if that
  validation changes.
- **`flock` exclusion is proven in-process.** `flock` locks are per open file
  description, so the test's probe conflicts exactly as another process's would,
  but it is a demonstration of the mechanism rather than a second `execve`.
- **Supersession is applied during the superseding memory's own sync.** A prior
  claim that first enters the graph *after* that sync is not retroactively
  retired, because nothing re-runs the earlier assertion. Re-syncing the
  superseding memory (edit it, or clear its commit marker) applies it; an
  incremental run over the new memory alone does not. There is no `--rebuild` flag
  on `engram-native-graph-sync`.

#### Changed — operational notes for this release

- **A native backend that Rust cannot serve now skips the graph sync** instead of
  falling back to the Graphiti writer. Writing the index nothing is reading
  presented as memories that saved fine and then could not be recalled. Set
  `graph.backend: graphiti_compat` to use the Python writer deliberately.
- **Re-run `engram-native-graph-sync --import-legacy-embeddings`** if you use the
  native backend — recommended rather than optional now, since it is what carries
  legacy facts (including unembedded ones) into the slug-scoped nodes that
  replaced the removed fulltext path. It now also deletes the `EngramLegacyEdge`
  cache the previous version created — those nodes are no longer read by anything
  and otherwise stay in the fulltext index forever. Until it is re-run, recall sees
  fewer legacy facts than before: the import is what carries them into the
  slug-scoped `EngramFact` nodes that the removed fulltext path used to serve.
- **`graph.backend: native` without an OpenAI-compatible `llama_cpp.url` and
  embedding endpoint** logs a skip from the daemon's graph job each run rather
  than writing anything. The config still loads (recall against an existing native
  index keeps working); set `graph.backend: graphiti_compat` or configure both
  endpoints.
- **The first Python vector sync after upgrading re-indexes the whole store,**
  because the freshness key now includes the embedding space. Expected once.
- **A URL with embedded credentials is now a config error.** Move it to the
  matching `api_key`.

## 1.1.0 — auto-recall, the console, and a graph that actually inserts

### Added
- **Auto-recall on every prompt.** `hooks/memory-recall-inject.py` (a `UserPromptSubmit`
  hook merged by the installer) injects the memories matching each prompt, so recall no
  longer depends on Claude choosing to call a recall tool. Names + descriptions only,
  **deduped per session** (a memory or fact is injected at most once per session, state
  under `~/.claude/logs/recall-inject/`), fail-open, ~0.3s. Configure under
  `recall.inject`; `ENGRAM_HOOK_DEBUG=1` explains any no-op.
- **`bin/memory_recall.py`** — one hybrid-recall implementation (RRF over graph +
  vector + keyword) shared by the hook, the console, and the `memory_recall_hybrid`
  MCP tool, which previously carried its own copy. Also a CLI:
  `memory_recall.py "<query>" --k 6 [--fast] [--json]`.
- **`bin/engram-tui.py`** — the engram console: dashboard, memories, recall, vector,
  graph, skills and queues in a stdlib `curses` UI. Mutations still go through
  `save_memory.sh` / `delete_memory.sh`.

### Removed
- **The GUI** (`bin/engram_api.py`, `bin/engram-ui.sh`, `ui/index.html`) — replaced by
  the console. It required FastAPI + uvicorn and a running server; `install.sh` and
  `uninstall.sh` clean up the old files.

### Changed
- Recall legs talk to Qdrant / Ollama / Neo4j over **HTTP instead of their client
  libraries** (`import qdrant_client` alone measured 0.78s against a 0.04s search), so
  the hook and console run on system `python3` with no venv: 1.85s → 0.3s.

### Fixed — the graph insert had been silently producing nothing
The nightly graph insert produced **zero rows for 7 consecutive nights** while every
timer stayed green. Three instances of one defect class — a single malformed record
aborting an entire run:
- A blank edge `fact` embeds to `[]` and Neo4j's `setRelationshipVectorProperty`
  rejects an empty vector: **1 factless edge out of 170 killed all 10 memories** in
  the batch. The fact is now synthesized from the triple instead of dropped.
- An entity with no `name` raised `KeyError` in the global type pre-pass, which runs
  *before* any insert — **4 nameless entities in one JSON blocked all 142 pending
  memories**. Guarded in both the pre-pass and the per-memory loop.
- An unbounded run is killed by the daemon's 3600s cap mid-extraction and commits
  nothing, so `task_graph` now passes `--limit`.

- **Extraction retries that can actually work.** The model can fall into a degenerate
  non-JSON reply and repeat it *byte-identically* (measured 3/3 at temperature 0.2), so
  retrying the same call is useless. `extract()` escalates sampling instead
  (`None → 0.6 → 1.0`). Stays on the local backend; no fallback provider.
- **`MENTIONS` are created on insert.** The insert built Entity nodes and Entity→Entity
  `RELATES_TO` but never linked the episode to what it mentions, leaving
  "which memories mention X" untraversable for **372 of 613 episodes**.
- **`--rebuild` no longer duplicates the graph.** It resets the local state file and
  deletes nothing in Neo4j, so on a populated graph it minted a second episode per
  memory — the opposite of what its own docstring claimed, and the source of 126
  duplicates. It now refuses a non-empty graph without `--force`.
- **Timeouts stop reporting success.** A timed-out task no longer stamps
  `daemon_state.json` as a completed run, and `maintenance` skips `memory_pipeline.sh`
  when `harvest` already ran it — without a dedicated fixate script both tasks ran the
  same pipeline twice a night.
- `MEMORY_FULL.md` is excluded from the store scan, so the index is not extracted as a
  memory.

### Added
- **`graph/graph_maint.py`** — repairs the sync path can't do itself: `--dedup`,
  `--prune-stale`, `--refresh-changed`, `--backfill-mentions`, `--prune-isolated`,
  `--all`. Dry-run by default. Every selection is `group_id`-scoped so a shared Neo4j is
  never touched; staleness is judged against `Episodic.source_md` rather than
  `sync_state` (bootstrap-era memories have no `sync_state` entry, which made the
  "293 changed memory(ies)" banner false — only 56 were real).
- **`install.sh` starts and verifies its dependencies.** It now runs `docker compose up -d`
  for Neo4j/Qdrant instead of printing the command, then checks the container restart
  policy and that docker is enabled at boot. Both compose files already declared
  `restart: unless-stopped`; nothing ever ran them. `--no-start-services` opts out.


## 1.0.0 — The autonomous release

engram now runs the **full memory lifecycle unattended** — encode, graduate,
consolidate, promote, prune — behind a **reversibility-tiered** safety model with a
**one-tap Telegram approval gate** for the few irreversible ops. **Zero slash commands
required.**

### Headline
- **Zero-command, fully autonomous.** Harvest → graduate → fixate → consolidate →
  promote all run on the 24/7 daemon. The curation/promotion commands are retired; ask
  in plain English (*"tidy my memories"*, *"make this a skill"*) for on-demand.
- **Reversibility-tiered safety.** Reversible/deterministic ops run silently; reversible
  judgment ops apply with a one-tap **UNDO**; irreversible/behavioral ops (skill installs,
  lossy merges, orphan prunes, permanent deletes) require a one-tap **approval** on
  Telegram — 72h TTL then **drop** (never default-apply).
- **Headless generation via cc-gateway (`ccg`).** Works from a systemd daemon with no
  interactive login; `fallback: claude` for hosts not behind a gateway.
- **Codex is optional.** The risky-op reviewer uses Codex if installed, else falls back
  to a human Telegram approval — most users run only Claude.

### Autonomy
- Async approval queue + Telegram gate: long-poll (no webhook/public endpoint),
  file-queue with atomic-rename state machine, opaque replay-proof callback ids,
  chat-id allowlist, artifact-hash-bound skill installs, weekly digest, probation sweep.
- **Compress-then-quarantine merges** — losslessness via *reversibility* (sources →
  `.quarantine/`, 30-day probation, one-tap undo), transaction-scoped backups,
  failure-atomic + freshness-checked undo.
- **Suspect lifecycle** — injection suspects auto-quarantine → Telegram RESTORE → auto-purge.
- **Orphan-prune proposer** and **explicit skill-promotion intent** (`promote: requested`).
- **Activity log** — a Telegram summary of every unattended run.
- **Cadences tuned to each stage's time-constant**: harvest hourly (idle-grace = only
  *finished* chats), fixate nightly, distill weekly, consolidate weekly.

### Safety hardening
- Centralized secret scanner (bearer/PEM/macaroon/BIP39/seed/WIF) on **every** writer,
  before the GitHub push, and before any text reaches an LLM.
- Harvest data-loss fixes: watermark advances only past harvested segments; holds on a
  garbage LLM response; partial-line safe.
- Injection: fail-closed deterministic denylist + `<system-reminder>` stripping at
  harvest (closes the self-poisoning loop); injection-resistant verdict parsing.
- Deterministic `MEMORY.md` index generation (no silent orphans, stays under the load limit).

### Recall
- Vector embeddings now include the memory **body** (was title-only).
- `memory_recall` consolidated to the hybrid ranker; deleted/renamed-memory poisoning fixed.

### Upgrading
`install.sh` is the idempotent updater — it preserves your `engram.yaml` and `daemon.env`
secrets, re-registers MCP, and surfaces new config keys. See **README → Updating** and
**AUTONOMY.md**.
