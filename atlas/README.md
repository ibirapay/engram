# Engram Memory Atlas

Maintained graph-first web UI for the local Engram installation. It inventories
every project store while labeling graph coverage honestly.

## Build

```bash
npm install
npm run build
```

The service runs `atlas_api.py`, which loads the existing Engram API from
`$ENGRAM_BIN`, adds the Atlas endpoints, and serves `dist/` **of its own
checkout** (the unit's `ENGRAM_UI_DIR` is overridden). Engram data stays under
`~/.claude`.

Atlas is deployed by hand: `install.sh` never builds, places or restarts it. It
only warns when an `engram-*.service` unit runs an `atlas_api.py` outside the
checkout being installed, or when that checkout has no `dist/index.html`. To
serve a checkout: point the unit's `ExecStart` at its `atlas/atlas_api.py` (keep
the `ENGRAM_BIN` and `ENGRAM_GRAPH` lines), run `npm ci && npm run build` here,
`systemctl daemon-reload`, restart the unit, and reload open browser tabs.

Atlas complements the upstream terminal UI. It requires the graph installation
and is deployed separately with the included systemd service template.

## Graph reads

Atlas never opens the graph itself. It runs `engram-graph-query` through
`engram_graph_query.py` (both loaded from `$ENGRAM_BIN`, so the helper and the
binary come from the same install), for whichever graph add-on the install
selects (sqlite or graphiti):

- **Memory map coverage:** one `evidence` call for every store a tenant owns
  (every store on an untenanted install), cached with the snapshot for 15 s.
- **Pending page:** one `synced-files` call with a 4 s budget, cached for 15 s,
  so the page's 5 s poll asks the graph at most once per 15 s.
- **System page:** `GET /api/graph/stats?scope=all`; the card reads
  `Graph · <add-on>` and is healthy only on a 200. A 503 shows the reason.

A graph that cannot be asked (no helper, no binary, a binary from an older
engram, Neo4j down, a timeout) shows as a warning, as "unknown" coverage, and on
the Pending page as unmeasured ("—", never a green "all clear"). A store no tenant owns is not sent and raises no warning.

## Graph semantics

- Solid arrows are explicit `[[wiki-links]]`.
- Dashed edges are shared extracted entities. They join memories of ONE store;
  none crosses a store or a tenant, and an entity found in more than
  `max(8, 2%)` of a store's memories is not drawn.
- Coverage is per store:
  - **Indexed**: the graph holds the memory's content.
  - **Unindexed**: the graph has nothing for this file yet.
  - **Stale**: indexed, but the file was edited since the sync (sha256 against the
    writer state; for a graph that records only a sync time, the file's mtime).
  - **Incomplete**: the graph has a record of the memory but not its content (an
    interrupted sync or a missing episode); the next graph sync or
    `graph_maint --reinsert-missing` repairs it. On a graphiti install Pending does not
    count these (the writer state calls them done); on sqlite it does (no sync marker).
  - **Unknown**: no tenant owns the store, or the graph could not be queried (the
    snapshot carries a warning for the second case).
- Semantic similarity is not represented as evidence.

The backend binds to loopback and remains exposed through the existing Traefik
route at `https://engram.home.arpa`.
