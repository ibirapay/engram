import React, {useCallback, useEffect, useMemo, useRef, useState} from "react";
import {createRoot} from "react-dom/client";
import cytoscape from "cytoscape";
import fcose from "cytoscape-fcose";
import {
  Activity, AlertTriangle, BookOpen, Boxes, BrainCircuit, ChevronLeft,
  ChevronRight, CircleDot, Database, ExternalLink, Filter, Focus, Gauge, GitBranch,
  HeartPulse, HelpCircle, Info, Layers3, List, LocateFixed, Menu, Network,
  Network as GraphIcon, PanelLeftClose, Puzzle, PanelRightClose, RefreshCw, ScrollText,
  Search, Server, Settings2, Sparkles, X, ZoomIn, ZoomOut,
} from "lucide-react";
import "./styles.css";

cytoscape.use(fcose);

const TYPE_LABELS = {project: "Project", reference: "Reference", feedback: "Feedback", user: "User"};
const STATUS_LABELS = {indexed: "Indexed", unindexed: "Unindexed", stale: "Stale", incomplete: "Incomplete", unknown: "Coverage unknown"};
const SOURCE_LABELS = {graph: "Graph", vector: "Vector", keyword: "Keyword"};

// Plain-English definitions for the operator jargon the UI surfaces. Kept in one
// place so the same wording is reused everywhere a term appears.
const HINTS = {
  slug: "The store ID used for its directory and tenant routing.",
  graphed: "Memories recorded as processed by graph sync.",
  graphPending: "On-disk memories still waiting for graph extraction.",
  stale: "Already graphed but edited since — needs re-extraction.",
  incomplete: "The graph has a record of this memory but not its content: an interrupted sync or a missing episode. The next graph sync or `graph_maint --reinsert-missing` repairs it.",
  harvest: "A model call that extracts graph entities and facts from a memory.",
  caller: "The process that made the model calls. Counts span a wide tail of the audit log, so every recent caller is visible even when one dominates the newest rows.",
  staging: "Short-term memories waiting for consolidation.",
  quarantine: "Memories held for review.",
  coverageUnknown: "No tenant owns this store, or the graph could not be queried (see the warning).",
  rrf: "RRF combines the rank from each search source; a result found by more sources can rank higher.",
  digest: "Short identifier for detecting identical prompts; prompt text is not shown.",
  genWindow: "Counted from the latest 300 audit events; a busy 5-minute window may be truncated.",
  addonBuilt: "Built: these binaries were compiled with this add-on. A Cargo-feature add-on that is not built needs a rebuild (install.sh) before it can be selected.",
  unassigned: "A memory store (a directory under ~/.claude/projects) whose slug is in no tenant's slugs: list. On a tenanted install it is refused, never adopted, so nothing recalls, indexes or graphs it.",
  addonConnected: "Read-only check of the client's own config files for the entries install.sh writes: the MCP server and the recall hook (or plugin). Connected means every piece is present; Not detected means the client has no config here (not installed, or Atlas runs under another HOME).",
  addonContract: "The version of the interface the add-on implements. 0 means a registry entry only, with no versioned interface yet.",
  recallRuns: "Recalls where the leg actually ran: answered, timed out or failed. A leg that is switched off or had nothing to do is counted separately and has no latency.",
  recallUnknown: "Floor decisions with no cosine to judge by, because the vector leg failed or timed out, or the memory is not indexed yet. A high share means the relevance floor cannot work and the vector leg is not.",
  recallTimeout: "Share of the leg's runs that hit its own deadline (2/5 of the hook's budget for the vector and graph legs, 3/5 for keyword).",
  scope: "Scope filters Atlas and Memories. Pending jobs covers all stores; Recall searches the -root store.",
};
const NAV = [
  ["atlas", "Atlas", Network],
  ["memories", "Memories", BookOpen],
  ["recall", "Recall", Sparkles],
  ["activity", "Activity", Activity],
  ["llm", "LLM Calls", ScrollText],
  ["tenants", "Tenants", Boxes],
  ["addons", "Add-ons", Puzzle],
  ["recall-health", "Recall health", Gauge],
  ["wiki", "Wiki", ExternalLink],
  ["system", "System", Server],
  ["models", "Models", BrainCircuit],
  ["config", "Configuration", Settings2],
];

async function api(path, options) {
  const response = await fetch(path, options);
  if (response.status === 401) {location.assign("/login"); throw new Error("Not signed in");}
  if (!response.ok) throw new Error((await response.text()) || `HTTP ${response.status}`);
  return response.json();
}

function useUrlState() {
  const initial = new URLSearchParams(location.search);
  const [view, setView] = useState(initial.get("view") || "atlas");
  const [project, setProject] = useState(initial.get("project") || localStorage.getItem("engram-project") || "all");
  const [node, setNode] = useState(initial.get("node") || "");
  useEffect(() => {
    const query = new URLSearchParams({view, project});
    if (node) query.set("node", node);
    history.replaceState(null, "", `?${query}`);
    localStorage.setItem("engram-project", project);
  }, [view, project, node]);
  return {view, setView, project, setProject, node, setNode};
}

function Badge({children, tone = "neutral"}) {
  return <span className={`badge badge-${tone}`}>{children}</span>;
}

// Keyboard-accessible inline help: a focusable info dot that reveals its text on
// hover AND on keyboard focus (the CSS tooltip keys off [data-tip]). The native
// title is a fallback for places a container would clip the CSS tooltip.
function Hint({text, label}) {
  return <span className="hint" tabIndex={0} role="note" data-tip={text} title={text}
    aria-label={label ? `${label}: ${text}` : text}><HelpCircle size={13}/></span>;
}

function TypeBadge({type}) {
  const safe = TYPE_LABELS[type] ? type : "unknown";
  return <Badge tone={safe}>{TYPE_LABELS[type] || "Other"}</Badge>;
}

function StatusBadge({status}) {
  return <Badge tone={`status-${status}`}>{STATUS_LABELS[status] || status}</Badge>;
}

function Notice({children, tone = "warning"}) {
  const Icon = tone === "info" ? Info : AlertTriangle;
  return <div className={`notice notice-${tone}`}><Icon size={15}/><span>{children}</span></div>;
}

// Error + retry affordance reused by pages that fetch independently of the main
// snapshot, so a failed request reads as a failure (not as empty/healthy data).
function InlineError({message, onRetry, label = "Retry"}) {
  return <div className="inline-error"><Notice>{message}</Notice>
    <button className="action-button" onClick={onRetry}><RefreshCw size={15}/>{label}</button></div>;
}

function Spinner({label = "Loading memories…"}) {
  return <div className="loading"><RefreshCw size={18}/><span>{label}</span></div>;
}

function Empty({title, detail}) {
  return <div className="empty"><CircleDot size={28}/><strong>{title}</strong><span>{detail}</span></div>;
}

function Navigation({view, setView, open, setOpen, wikiUrl, wikiOff}) {
  return <aside className={`navigation ${open ? "nav-open" : ""}`}>
    <div className="brand"><div className="brand-mark"><BrainCircuit size={23}/></div><div><strong>Engram</strong><span>Memory Atlas</span></div></div>
    <nav aria-label="Primary navigation">
      {NAV.filter(([id]) => !(id === "wiki" && wikiOff)).map(([id, label, Icon]) => {
        // "Wiki" is absent where addons.wiki is off for every tenant. Otherwise it opens the selected tenant's SilverBullet vault in a new tab — a
        // different origin with its own login, so a link, never an embed. With no
        // resolvable tenant (scope=all / untenanted) it falls back to the Tenants view.
        if (id === "wiki") {
          return wikiUrl
            ? <a key={id} className="nav-external" href={wikiUrl} target="_blank" rel="noopener noreferrer" title={label} aria-label={`${label} (opens in a new tab)`} onClick={() => setOpen(false)}>
                <Icon size={18}/><span>{label}</span></a>
            : <button key={id} title="Select a tenant's project to open its wiki" aria-label="Wiki — select a tenant's project to open its wiki" onClick={() => {setView("tenants"); setOpen(false);}}>
                <Icon size={18}/><span>{label}</span></button>;
        }
        return <button key={id} className={view === id ? "active" : ""} title={label} aria-label={label} aria-current={view === id ? "page" : undefined} onClick={() => {setView(id); setOpen(false);}}>
          <Icon size={18}/><span>{label}</span>
        </button>;
      })}
    </nav>
    <div className="nav-foot"><span className="pulse"/>Local memory system</div>
  </aside>;
}

function Coverage({coverage, compact = false}) {
  if (!coverage) return null;
  return <div className={`coverage ${compact ? "compact" : ""}`}>
    <span><i className="dot indexed"/>{coverage.indexed} indexed</span>
    {!!coverage.stale && <span><i className="dot stale"/>{coverage.stale} stale</span>}
    {!!coverage.incomplete && <span><i className="dot incomplete"/>{coverage.incomplete} incomplete</span>}
    <span><i className="dot unknown"/>{coverage.unknown} unknown</span>
    <span className="coverage-total">{coverage.totalMemories} total</span>
  </div>;
}

function WorkspaceHeader({view, project, setProject, projects, coverage, setNavOpen}) {
  const title = NAV.find(([id]) => id === view)?.[1] || "Atlas";
  // Group the scope list by owning tenant when tenancy is configured; projects
  // with no tenant fall into a trailing "Unassigned" group. Untenanted installs
  // (no project carries a tenant) keep the original flat list.
  const grouped = useMemo(() => {
    const groups = new Map();
    for (const item of projects) {
      const key = item.tenant || "Unassigned";
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(item);
    }
    return [...groups.entries()].sort(([a], [b]) =>
      a === "Unassigned" ? 1 : b === "Unassigned" ? -1 : a.localeCompare(b));
  }, [projects]);
  const tenantAware = projects.some(item => item.tenant);
  const Option = item => <option key={item.id} value={item.id}>{item.label} · {item.count}</option>;
  return <header className="workspace-header">
    <button className="icon-button menu-button" onClick={() => setNavOpen(true)} aria-label="Open navigation"><Menu size={20}/></button>
    <div className="workspace-title"><span>Engram</span><h1>{title}</h1></div>
    <div className="header-actions">
      <Coverage coverage={coverage} compact/>
      <label className="scope-select"><span>Scope<Hint text={HINTS.scope} label="Scope"/></span><select value={project} onChange={e => setProject(e.target.value)}>
        <option value="all">All projects</option>
        {tenantAware
          ? grouped.map(([tenant, items]) => <optgroup key={tenant} label={tenant}>{items.map(Option)}</optgroup>)
          : projects.map(Option)}
      </select></label>
    </div>
  </header>;
}

function MemoryListItem({node, selected, onSelect}) {
  return <button className={`memory-item ${selected ? "selected" : ""}`} onClick={() => onSelect(node.id)}>
    <span className={`memory-orb type-${TYPE_LABELS[node.type] ? node.type : "unknown"}`}/>
    <span className="memory-copy"><strong>{node.name}</strong><small>{node.description || node.file}</small><span className="memory-meta">{node.projectLabel}<i/> {node.file}</span></span>
    <span className={`status-pin status-${node.indexStatus}`} title={STATUS_LABELS[node.indexStatus]}/>
  </button>;
}

function GraphCanvas({snapshot, nodes, layers, query, selectedId, onSelect, focusMode, onFocusMode}) {
  const holder = useRef(null);
  const cyRef = useRef(null);
  const selectRef = useRef(onSelect);
  selectRef.current = onSelect;

  const elements = useMemo(() => {
    const visibleIds = new Set(nodes.map(node => node.id));
    let allowed = visibleIds;
    if (focusMode && selectedId) {
      const neighborIds = new Set([selectedId]);
      snapshot.edges.forEach(edge => {
        if (edge.source === selectedId) neighborIds.add(edge.target);
        if (edge.target === selectedId) neighborIds.add(edge.source);
      });
      allowed = new Set([...visibleIds].filter(id => neighborIds.has(id)));
    }
    const nodeElements = snapshot.nodes.filter(node => allowed.has(node.id)).map(node => ({
      data: node,
      classes: `memory type-${TYPE_LABELS[node.type] ? node.type : "unknown"} status-${node.indexStatus}`,
    }));
    const edgeElements = snapshot.edges.filter(edge => allowed.has(edge.source) && allowed.has(edge.target) && layers[edge.kind]).map(edge => ({
      data: edge,
      classes: edge.kind,
    }));
    return [...nodeElements, ...edgeElements];
  }, [snapshot, nodes, layers, focusMode, selectedId]);

  useEffect(() => {
    if (!holder.current) return undefined;
    const cy = cytoscape({
      container: holder.current,
      elements,
      minZoom: 0.18,
      maxZoom: 2.6,
      wheelSensitivity: 0.18,
      selectionType: "single",
      style: [
        {selector: "node", style: {"background-color": "#64748b", width: 25, height: 25, label: "data(name)", color: "#dbe6f3", "font-size": 9, "text-valign": "bottom", "text-margin-y": 7, "text-max-width": 100, "text-wrap": "ellipsis", "overlay-opacity": 0}},
        {selector: "node.type-project", style: {"background-color": "#34d399"}},
        {selector: "node.type-reference", style: {"background-color": "#60a5fa"}},
        {selector: "node.type-feedback", style: {"background-color": "#fbbf24"}},
        {selector: "node.type-user", style: {"background-color": "#a78bfa"}},
        {selector: "node.status-unknown", style: {"border-width": 2, "border-color": "#64748b", "border-style": "dashed", opacity: 0.66}},
        {selector: "node.status-unindexed", style: {"border-width": 2, "border-color": "#94a3b8", "border-style": "dashed"}},
        {selector: "node.status-stale", style: {"border-width": 3, "border-color": "#fcd34d"}},
        {selector: "node.status-incomplete", style: {"border-width": 3, "border-color": "#fb923c", "border-style": "double"}},
        {selector: "node:selected", style: {"border-width": 4, "border-color": "#5eead4", width: 33, height: 33, "z-index": 20}},
        {selector: "node.search-match", style: {"border-width": 4, "border-color": "#f8d66d", width: 31, height: 31, opacity: 1}},
        {selector: "node.search-dim", style: {opacity: 0.17, label: ""}},
        {selector: "edge", style: {width: 1.3, "line-color": "#4c6078", "curve-style": "bezier", opacity: 0.58}},
        {selector: "edge.wiki_link", style: {"line-color": "#5eead4", "target-arrow-color": "#5eead4", "target-arrow-shape": "triangle", "arrow-scale": 0.7, opacity: 0.9}},
        {selector: "edge.shared_entity", style: {"line-style": "dashed", "line-color": "#7c8da3", width: "mapData(count, 1, 8, 1, 4)"}},
        {selector: "edge:selected", style: {"line-color": "#f8d66d", "target-arrow-color": "#f8d66d", opacity: 1, width: 3, "z-index": 20}},
        {selector: ".neighborhood-dim", style: {opacity: 0.1, label: ""}},
      ],
      layout: {name: "fcose", quality: "default", randomize: true, animate: true, animationDuration: 450, nodeRepulsion: 5200, idealEdgeLength: 95, gravity: 0.22, padding: 45},
    });
    cy.on("tap", "node", event => selectRef.current({kind: "memory", id: event.target.id()}));
    cy.on("tap", "edge", event => selectRef.current({kind: "edge", id: event.target.id(), data: event.target.data()}));
    cy.on("tap", event => {if (event.target === cy) selectRef.current(null);});
    cyRef.current = cy;
    return () => {cy.destroy(); cyRef.current = null;};
  }, [elements]);

  useEffect(() => {
    const cy = cyRef.current;
    if (!cy) return;
    cy.elements().unselect();
    cy.elements().removeClass("neighborhood-dim");
    if (!selectedId) return;
    const selected = cy.getElementById(selectedId);
    if (!selected.length) return;
    selected.select();
    const keep = selected.closedNeighborhood();
    cy.elements().difference(keep).addClass("neighborhood-dim");
  }, [selectedId, elements]);

  useEffect(() => {
    const cy = cyRef.current;
    if (!cy) return;
    cy.nodes().removeClass("search-match search-dim");
    const normalized = query.trim().toLowerCase();
    if (!normalized) return;
    cy.nodes().forEach(node => {
      const data = node.data();
      const haystack = `${data.name} ${data.description} ${data.file}`.toLowerCase();
      node.addClass(haystack.includes(normalized) ? "search-match" : "search-dim");
    });
  }, [query, elements]);

  const command = action => {
    const cy = cyRef.current;
    if (!cy) return;
    if (action === "fit") cy.animate({fit: {eles: cy.elements(), padding: 44}, duration: 180});
    if (action === "in") cy.zoom({level: Math.min(cy.zoom() * 1.25, cy.maxZoom()), renderedPosition: {x: cy.width() / 2, y: cy.height() / 2}});
    if (action === "out") cy.zoom({level: Math.max(cy.zoom() / 1.25, cy.minZoom()), renderedPosition: {x: cy.width() / 2, y: cy.height() / 2}});
  };

  return <div className="graph-stage">
    <div ref={holder} className="graph-canvas" aria-label="Interactive memory graph"/>
    {!elements.some(item => !item.data.source) && <Empty title="No memories in this scope" detail="Choose another project above, or add a memory to a store and refresh."/>}
    <div className="graph-controls">
      <button onClick={() => command("fit")} title="Fit graph" aria-label="Fit graph to view"><LocateFixed size={17}/></button>
      <button onClick={() => command("in")} title="Zoom in" aria-label="Zoom in"><ZoomIn size={17}/></button>
      <button onClick={() => command("out")} title="Zoom out" aria-label="Zoom out"><ZoomOut size={17}/></button>
      {selectedId && <button className={focusMode ? "active" : ""} aria-pressed={focusMode} onClick={() => onFocusMode(!focusMode)} title="Focus neighborhood" aria-label="Focus on selected memory's neighborhood"><Focus size={17}/></button>}
    </div>
    <div className="graph-legend" aria-label="Graph legend">
      <span className="legend-group">Types
        <i className="node-dot type-project" title="Project"/><i className="node-dot type-reference" title="Reference"/>
        <i className="node-dot type-feedback" title="Feedback"/><i className="node-dot type-user" title="User"/>
      </span>
      <span><i className="node-key stale"/>Stale</span>
      <span><i className="node-key incomplete"/>Incomplete</span>
      <span><i className="node-key unknown"/>Unindexed / unknown</span>
      <span><i className="line wiki"/>Wiki-link</span>
      <span><i className="line shared"/>Shared entity</span>
    </div>
  </div>;
}

function MemoryInspector({node, onClose}) {
  const [detail, setDetail] = useState(null);
  const [error, setError] = useState("");
  useEffect(() => {
    setDetail(null); setError("");
    api(`/api/atlas/memory?project=${encodeURIComponent(node.project)}&file=${encodeURIComponent(node.file)}`).then(setDetail).catch(error => setError(error.message));
  }, [node.id]);
  return <div className="inspector-content">
    <div className="inspector-head"><div><span className="eyebrow">Memory</span><h2>{node.name}</h2></div><button className="icon-button" onClick={onClose} aria-label="Close inspector"><X size={19}/></button></div>
    <div className="badge-row"><TypeBadge type={node.type}/><StatusBadge status={node.indexStatus}/></div>
    <p className="description">{node.description || "No description provided."}</p>
    <dl className="metadata"><div><dt>Project</dt><dd>{node.projectLabel}</dd></div><div><dt>File</dt><dd>{node.file}</dd></div><div><dt>Entities</dt><dd>{node.entityCount || 0}</dd></div></dl>
    <section><h3>Content</h3>{error && <Notice>{error}</Notice>}{!detail && !error ? <Spinner label="Loading content…"/> : <pre className="memory-content">{detail?.content}</pre>}</section>
  </div>;
}

function EdgeInspector({edge, snapshot, onSelectMemory, onClose}) {
  const left = snapshot.nodes.find(node => node.id === edge.source);
  const right = snapshot.nodes.find(node => node.id === edge.target);
  const wiki = edge.kind === "wiki_link";
  return <div className="inspector-content">
    <div className="inspector-head"><div><span className="eyebrow">Connection</span><h2>{wiki ? "Explicit link" : "Shared context"}</h2></div><button className="icon-button" onClick={onClose}><X size={19}/></button></div>
    <div className="connection-flow"><button onClick={() => onSelectMemory(left?.id)}>{left?.name}</button><span><GitBranch size={16}/></span><button onClick={() => onSelectMemory(right?.id)}>{right?.name}</button></div>
    <p className="description">{wiki ? `${left?.name} explicitly links to ${right?.name}.` : `These memories share ${edge.count} indexed ${edge.count === 1 ? "entity" : "entities"}. This is extracted evidence, not a similarity score.`}</p>
    {!wiki && <section><h3>Shared entities</h3><div className="entity-list">{edge.entities?.map(entity => <span key={entity}>{entity}</span>)}</div>{edge.truncated && <small>Additional entities are omitted from this compact response.</small>}</section>}
  </div>;
}

function AtlasPage({snapshot, selected, setSelected}) {
  const [query, setQuery] = useState("");
  const [type, setType] = useState("all");
  const [status, setStatus] = useState("all");
  const [layers, setLayers] = useState({wiki_link: true, shared_entity: true});
  const [listOpen, setListOpen] = useState(true);
  const [focusMode, setFocusMode] = useState(false);
  const selectedId = selected?.kind === "memory" ? selected.id : "";
  const selectedNode = snapshot.nodes.find(node => node.id === selectedId);
  const filtered = useMemo(() => snapshot.nodes.filter(node => (type === "all" || node.type === type) && (status === "all" || node.indexStatus === status)), [snapshot, type, status]);
  const matches = useMemo(() => {
    const normalized = query.trim().toLowerCase();
    if (!normalized) return filtered;
    return filtered.filter(node => `${node.name} ${node.description} ${node.file} ${node.projectLabel}`.toLowerCase().includes(normalized));
  }, [filtered, query]);
  const choose = choice => {setSelected(choice); setFocusMode(false);};
  return <div className="atlas-page">
    <div className="atlas-toolbar">
      <button className={`icon-button ${listOpen ? "active" : ""}`} aria-pressed={listOpen} onClick={() => setListOpen(!listOpen)} title="Toggle results list" aria-label="Toggle results list"><PanelLeftClose size={18}/></button>
      <label className="search-field"><Search size={17}/><input value={query} onChange={event => setQuery(event.target.value)} placeholder="Find a memory…" aria-label="Find a memory"/></label>
      <label className="filter-control"><Filter size={15}/><select value={type} onChange={event => setType(event.target.value)} aria-label="Filter by type"><option value="all">All types</option>{Object.entries(TYPE_LABELS).map(([id, label]) => <option key={id} value={id}>{label}</option>)}</select></label>
      <label className="filter-control"><Database size={15}/><select value={status} onChange={event => setStatus(event.target.value)} aria-label="Filter by coverage"><option value="all">Any coverage</option>{Object.entries(STATUS_LABELS).map(([id, label]) => <option key={id} value={id}>{label}</option>)}</select></label>
      <div className="layer-controls"><span><Layers3 size={15}/>Layers</span><button className={layers.wiki_link ? "active" : ""} aria-pressed={layers.wiki_link} onClick={() => setLayers({...layers, wiki_link: !layers.wiki_link})}>Links</button><button className={layers.shared_entity ? "active" : ""} aria-pressed={layers.shared_entity} onClick={() => setLayers({...layers, shared_entity: !layers.shared_entity})}>Entities</button></div>
      <span className="shown-count">{filtered.length} / {snapshot.nodes.length}</span>
      <div className="mobile-view-switch" role="group" aria-label="Choose list or graph view">
        <button className={listOpen ? "active" : ""} aria-pressed={listOpen} onClick={() => setListOpen(true)}><List size={14}/>List</button>
        <button className={!listOpen ? "active" : ""} aria-pressed={!listOpen} onClick={() => setListOpen(false)}><GraphIcon size={14}/>Graph</button>
      </div>
    </div>
    {snapshot.warnings.map(warning => <Notice key={warning}>{warning}</Notice>)}
    {focusMode && <div className="focus-banner"><Focus size={15}/>Focused on {selectedNode?.name}<button onClick={() => setFocusMode(false)}>Return to overview</button></div>}
    <div className={`atlas-workspace ${listOpen ? "with-results" : ""} ${selected ? "with-inspector" : ""}`}>
      {listOpen && <aside className="results-panel"><div className="panel-title"><div><strong>Memories</strong><span>{matches.length} shown</span></div><button className="icon-button" onClick={() => setListOpen(false)}><ChevronLeft size={18}/></button></div><div className="memory-list">{matches.map(node => <MemoryListItem key={node.id} node={node} selected={selectedId === node.id} onSelect={id => choose({kind: "memory", id})}/>)}{!matches.length && <Empty title="No matches" detail="Clear or change your filters."/>}</div></aside>}
      <GraphCanvas snapshot={snapshot} nodes={filtered} layers={layers} query={query} selectedId={selectedId || selected?.id} onSelect={choose} focusMode={focusMode} onFocusMode={setFocusMode}/>
      {selected && <aside className="inspector">{selected.kind === "memory" && selectedNode ? <MemoryInspector node={selectedNode} onClose={() => choose(null)}/> : selected.kind === "edge" ? <EdgeInspector edge={selected.data} snapshot={snapshot} onSelectMemory={id => choose({kind: "memory", id})} onClose={() => choose(null)}/> : null}</aside>}
    </div>
  </div>;
}

function MemoriesPage({snapshot, selectedId, setSelectedId}) {
  const [query, setQuery] = useState("");
  const [type, setType] = useState("all");
  const selected = snapshot.nodes.find(node => node.id === selectedId) || snapshot.nodes[0];
  const shown = snapshot.nodes.filter(node => (type === "all" || node.type === type) && `${node.name} ${node.description} ${node.file}`.toLowerCase().includes(query.toLowerCase()));
  return <div className="page-content memories-page"><div className="content-toolbar"><label className="search-field"><Search size={17}/><input value={query} onChange={event => setQuery(event.target.value)} placeholder="Search all memories…"/></label><select value={type} onChange={event => setType(event.target.value)}><option value="all">All types</option>{Object.entries(TYPE_LABELS).map(([id, label]) => <option key={id} value={id}>{label}</option>)}</select></div><div className="reader-layout"><div className="reader-list">{shown.map(node => <MemoryListItem key={node.id} node={node} selected={selected?.id === node.id} onSelect={setSelectedId}/>)}{!shown.length && <Empty title="No matches" detail="No memory matches this search in the current scope."/>}</div><article className="reader">{selected ? <MemoryInspector node={selected} onClose={() => setSelectedId("")}/> : <Empty title="No memories" detail="This project scope has no memory files."/>}</article></div></div>;
}

function RecallPage({onLocate}) {
  const [query, setQuery] = useState("");
  const [result, setResult] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const run = async () => {
    if (!query.trim()) return;
    setBusy(true); setError("");
    try {setResult(await api(`/api/recall/hybrid?k=10&q=${encodeURIComponent(query)}`));} catch (error) {setError(error.message);} finally {setBusy(false);}
  };
  return <div className="page-content recall-page"><Notice tone="info">Recall currently searches the active <code>-root</code> store. All-project recall is not implied.</Notice><section className="hero-search"><span className="eyebrow">Hybrid recall</span><h2>What do you want to remember?</h2><div><Search size={19}/><input value={query} onChange={event => setQuery(event.target.value)} onKeyDown={event => event.key === "Enter" && run()} placeholder="Ask about a project, decision, person, or system…" aria-label="Recall query"/><button onClick={run} disabled={busy}>{busy ? "Searching…" : "Recall"}</button></div></section>{error && <Notice>{error}</Notice>}{result && (result.results.length
    ? <div className="recall-results"><div className="section-heading"><h3>Results<Hint text={HINTS.rrf} label="Ranking"/></h3><span>{result.results.length} memories · {result.sources_used.join(" + ") || "no rankers"}</span></div>{result.results.map(item => <article key={item.file}><div><div className="source-chips">{(item.sources || []).map(src => <span key={src} className={`source-chip source-${src}`}>{SOURCE_LABELS[src] || src}</span>)}{item.type && <TypeBadge type={item.type}/>}</div><h3>{item.name}</h3><p>{item.description}</p>{item.facts?.map((fact, index) => <blockquote key={index}>{fact}</blockquote>)}</div><button onClick={() => onLocate(`-root:${item.file}`)}><LocateFixed size={16}/>Locate</button></article>)}</div>
    : <Empty title="No results" detail="No memory in the -root store matched this query. Try different words."/>)}</div>;
}

function ActivityPage({snapshot}) {
  const [queues, setQueues] = useState(null);
  const [qErr, setQErr] = useState("");
  const loadQ = useCallback(() => {api("/api/queues").then(q => {setQueues(q); setQErr("");}).catch(e => setQErr(e.message));}, []);
  useEffect(() => {loadQ();}, [loadQ]);
  const cards = [{label: "Indexed", value: snapshot.coverage.indexed, tone: "indexed"}, {label: "Stale", value: snapshot.coverage.stale, tone: "stale", hint: HINTS.stale}, {label: "Incomplete", value: snapshot.coverage.incomplete || 0, tone: "incomplete", hint: HINTS.incomplete}, {label: "Unindexed", value: snapshot.coverage.unindexed, tone: "unindexed"}, {label: "Coverage unknown", value: snapshot.coverage.unknown, tone: "unknown", hint: HINTS.coverageUnknown}];
  // One fetch feeds both queues, so a failure shows error + retry in each panel
  // rather than rendering as two "clear" queues (a healthy-looking lie).
  const body = (items, emptyTitle, emptyDetail) => qErr
    ? <InlineError message={qErr} onRetry={loadQ}/>
    : !queues ? <Spinner label="Loading queue…"/>
    : items.length ? items.map(item => <div className="queue-item" key={item}>{item}</div>)
    : <Empty title={emptyTitle} detail={emptyDetail}/>;
  return <div className="page-content"><div className="metric-grid">{cards.map(card => <div className="metric-card" key={card.label}><i className={`dot ${card.tone}`}/><span>{card.label}{card.hint && <Hint text={card.hint} label={card.label}/>}</span><strong>{card.value}</strong></div>)}</div><div className="two-column"><section className="panel"><div className="section-heading"><h3>Staging<Hint text={HINTS.staging} label="Staging"/></h3><Badge>{queues ? queues.staging.length : "—"}</Badge></div>{body(queues?.staging || [], "Staging is clear", "No short-term memories are waiting.")}</section><section className="panel"><div className="section-heading"><h3>Quarantine<Hint text={HINTS.quarantine} label="Quarantine"/></h3><Badge>{queues ? queues.quarantine.length : "—"}</Badge></div>{body(queues?.quarantine || [], "Quarantine is clear", "No suspect memories require review.")}</section></div></div>;
}

function fmtAgo(ts) {
  if (!ts) return "—";
  const s = Math.max(0, Math.floor(Date.now() / 1000 - ts));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
}

function LlmPage() {
  const [data, setData] = useState(null);
  const [dataErr, setDataErr] = useState("");
  const [pending, setPending] = useState(null);
  const [pendingErr, setPendingErr] = useState("");
  const [paused, setPaused] = useState(false);
  const [limit, setLimit] = useState(300);
  const [callerFilter, setCallerFilter] = useState("all");
  const [hideCleared, setHideCleared] = useState(false);
  const loadData = useCallback(() => {api(`/api/atlas/llm?limit=${limit}`).then(d => {setData(d); setDataErr("");}).catch(e => setDataErr(e.message));}, [limit]);
  const loadPending = useCallback(() => {api("/api/atlas/pending").then(p => {setPending(p); setPendingErr("");}).catch(e => setPendingErr(e.message));}, []);
  const load = useCallback(() => {loadData(); loadPending();}, [loadData, loadPending]);
  useEffect(() => {
    load();
    if (paused) return undefined;
    const id = setInterval(load, 5000);
    return () => clearInterval(id);
  }, [load, paused]);

  // Pending jobs render independently of the audit log, so a missing audit module
  // (captured === "unavailable") never hides the daemon's on-disk backlog.
  const stores = pending?.stores || [];
  const shownStores = hideCleared ? stores.filter(s => s.pending_total > 0 || s.graph_known === false) : stores;
  const num = (v, tone = "status-stale") => v ? <Badge tone={tone}>{v}</Badge> : <span className="cell-zero">0</span>;
  // A graph that could not be asked reports zeros for the affected stores; those are
  // "unmeasured", not "drained", so they render as a dash and never as "all clear".
  const unknownStores = pending?.totals?.graph_unknown_stores || 0;
  const unmeasured = unknownStores > 0 || (pending?.warnings || []).length > 0;
  const graphCell = (s, v) => s.graph_known === false ? <span className="cell-zero" title="The graph could not be asked for this store">—</span> : v;
  const pendingSection = <section className="panel">
    <div className="section-heading"><h3>Pending jobs</h3>
      {pending && <div className="badge-row inline">
        <Badge tone={unmeasured ? "neutral" : pending.totals.graph ? "status-stale" : "ok"}>{unmeasured && !pending.totals.graph ? "— graph" : `${pending.totals.graph} graph`}</Badge>
        {unknownStores ? <Badge tone="neutral">{unknownStores} graph unmeasured</Badge> : null}
        {pending.totals.stale ? <Badge tone="status-stale">{pending.totals.stale} stale</Badge> : null}
        {pending.totals.stale_unmeasured ? <Badge tone="neutral">{pending.totals.stale_unmeasured} stale unmeasured</Badge> : null}
        {pending.totals.staging ? <Badge tone="status-stale">{pending.totals.staging} staging</Badge> : null}
        {pending.totals.quarantine ? <Badge tone="danger">{pending.totals.quarantine} quarantine</Badge> : null}
        {pending.totals.pending === 0 && !unmeasured ? <Badge tone="ok">all clear</Badge> : null}
      </div>}
    </div>
    <p className="panel-hint">Every store's on-disk backlog the daemon still has to work through. <strong>Graph</strong> = memories not yet extracted into the graph — each becomes a <code className="tip" tabIndex={0} data-tip={HINTS.harvest} title={HINTS.harvest}>harvest</code> call below as the sync reaches it. <strong>Stale</strong> was graphed but edited since; <strong>staging</strong> awaits consolidation; <strong>quarantine</strong> awaits review.</p>
    {pendingErr ? <InlineError message={pendingErr} onRetry={loadPending}/>
      : !pending ? <Spinner label="Loading backlog…"/>
      : <>
        {(pending.warnings || []).map(warning => <Notice key={warning}>{warning}</Notice>)}
        {pending.tenants.length > 1 && <>
          <div className="sub-heading"><h4>By tenant</h4></div>
          <div className="llm-table-wrap"><table className="llm-table">
            <thead><tr><th>Tenant</th><th className="num">Stores</th><th className="num">Graph</th><th className="num">Stale</th><th className="num">Staging</th><th className="num">Quarantine</th><th className="num">Pending</th></tr></thead>
            <tbody>{pending.tenants.map(t => <tr key={t.label} className={t.pending_total || t.graph_unknown_stores ? "" : "cleared"}>
              <td>{t.label}</td>
              <td className="num">{t.stores}</td>
              <td className="num">{t.graph_unknown_stores && !t.graph ? <span className="cell-zero" title="The graph could not be asked for these stores">—</span> : num(t.graph)}</td>
              <td className="num">{num(t.stale)}</td>
              <td className="num">{num(t.staging)}</td>
              <td className="num">{num(t.quarantine, "danger")}</td>
              <td className="num"><strong>{t.pending_total}</strong></td>
            </tr>)}</tbody>
          </table></div>
        </>}
        <div className="sub-heading"><h4>By store</h4>
          <label className="toggle-inline"><input type="checkbox" checked={hideCleared} onChange={e => setHideCleared(e.target.checked)}/>Hide cleared</label>
        </div>
        <div className="llm-table-wrap"><table className="llm-table">
          <thead><tr>
            <th>Store<Hint text={HINTS.slug} label="Store"/></th><th>Tenant</th>
            <th className="num">Graphed<Hint text={HINTS.graphed} label="Graphed"/></th>
            <th className="num">On disk</th>
            <th className="num">Graph pending<Hint text={HINTS.graphPending} label="Graph pending"/></th>
            <th className="num">Stale<Hint text={HINTS.stale} label="Stale"/></th>
            <th className="num">Staging<Hint text={HINTS.staging} label="Staging"/></th>
            <th className="num">Quarantine<Hint text={HINTS.quarantine} label="Quarantine"/></th>
          </tr></thead>
          <tbody>{shownStores.map(s => <tr key={s.slug} className={s.pending_total || s.graph_known === false ? "" : "cleared"}>
            <td title={s.slug}>{s.label}</td>
            <td>{s.tenant || "—"}{s.graph_scope === false && <Hint text="No tenant owns this store, so it has no graph scope: its memories are never synced to the graph." label="No graph scope"/>}</td>
            <td className="num">{graphCell(s, s.graphed)}</td>
            <td className="num">{s.on_disk}</td>
            <td className="num">{graphCell(s, num(s.graph_pending))}</td>
            <td className="num">{graphCell(s, num(s.stale))}</td>
            <td className="num">{num(s.staging)}</td>
            <td className="num">{num(s.quarantine, "danger")}</td>
          </tr>)}
          {!shownStores.length && <tr><td colSpan="8"><Empty title="No pending work" detail={unmeasured ? "Nothing pending on disk, but the graph could not be asked, so graph backlog is unmeasured." : "Every store is harvested, consolidated and reviewed."}/></td></tr>}</tbody>
        </table></div>
      </>}
  </section>;

  let auditSections;
  if (dataErr) {
    auditSections = <InlineError message={dataErr} onRetry={loadData}/>;
  } else if (!data) {
    auditSections = <Spinner label="Loading LLM activity…"/>;
  } else if (data.captured === "unavailable") {
    auditSections = <Empty title="LLM audit unavailable" detail="The audit module or its log is not present yet. Trigger a generation call, then refresh."/>;
  } else {
    const events = data.events || [];
    const loops = data.loops || [];
    const callers = data.callers || [];
    const filteredEvents = callerFilter === "all" ? events : events.filter(e => e.proc === callerFilter);
    const now = Date.now() / 1000;
    const recent = events.filter(e => e.kind !== "health" && now - (e.ts || 0) <= 300);
    const distinct = new Set(recent.map(e => e.digest)).size;
    const repeatRatio = recent.length ? Math.round((1 - distinct / recent.length) * 100) : 0;
    const cards = [
      {label: "Gen calls / 5 min", value: recent.length, tone: "indexed", hint: HINTS.genWindow},
      {label: "Distinct prompts", value: distinct, tone: "unknown"},
      {label: "Repeat ratio", value: `${repeatRatio}%`, tone: repeatRatio >= 50 ? "stale" : "indexed"},
    ];
    auditSections = <>
      <div className="metric-grid metric-grid-3">{cards.map(c => <div className="metric-card" key={c.label}><i className={`dot ${c.tone}`}/><span>{c.label}{c.hint && <Hint text={c.hint} label={c.label}/>}</span><strong>{c.value}</strong></div>)}</div>
      <section className="panel">
        <div className="section-heading"><h3>Possible loops</h3><Badge tone={loops.length ? "danger" : "ok"}>{loops.length}</Badge></div>
        <p className="panel-hint">Exact-repeat detector: the same prompt re-sent to the model. Prompts differing only by a timestamp or whitespace won't match; health probes are excluded.</p>
        {loops.length
          ? loops.map(g => <Notice key={`${g.digest}-${g.proc}`} tone="warning"><strong>{g.count}×</strong>&nbsp; {g.model || "?"} · {g.role || "—"} · {g.proc} · over {Math.max(1, Math.round((g.last_ts || 0) - (g.first_ts || 0)))}s · <code>{g.digest}</code></Notice>)
          : <Empty title="No repeated prompts" detail="No identical generation call has recurred in the window."/>}
      </section>
      <section className="panel">
        <div className="section-heading"><h3>Callers<Hint text={HINTS.caller} label="Callers"/></h3><Badge>{callers.length}</Badge></div>
        <p className="panel-hint">Every process that has recently called the model, so a quiet caller stays visible even when one noisy caller dominates the stream below.</p>
        {callers.length
          ? <div className="llm-table-wrap"><table className="llm-table">
              <thead><tr><th>Caller</th><th className="num">Calls</th><th>Last seen</th><th className="num">OK</th><th className="num">Empty</th><th className="num">Error</th><th className="num">Health</th><th>Roles</th></tr></thead>
              <tbody>{callers.map(c => <tr key={c.proc}>
                <td className="llm-mono">{c.proc}</td>
                <td className="num">{c.count}</td>
                <td><span className="tip" tabIndex={0} data-tip={c.last_ts ? new Date(c.last_ts * 1000).toLocaleString() : "unknown"} title={c.last_ts ? new Date(c.last_ts * 1000).toLocaleString() : ""}>{fmtAgo(c.last_ts)}</span></td>
                <td className="num">{c.ok || "—"}</td>
                <td className="num">{c.empty || "—"}</td>
                <td className="num">{c.error ? <Badge tone="danger">{c.error}</Badge> : "—"}</td>
                <td className="num">{c.health || "—"}</td>
                <td>{Object.keys(c.roles || {}).join(", ") || "—"}</td>
              </tr>)}</tbody>
            </table></div>
          : <Empty title="No callers recorded" detail="No process has logged a model call yet."/>}
      </section>
      <section className="panel">
        <div className="section-heading"><h3>Recent calls</h3>
          <div className="recent-controls">
            <label className="mini-select">Caller<select value={callerFilter} onChange={e => setCallerFilter(e.target.value)}><option value="all">All ({events.length})</option>{callers.map(c => <option key={c.proc} value={c.proc}>{c.proc}</option>)}</select></label>
            <label className="mini-select">Load<select value={limit} onChange={e => setLimit(Number(e.target.value))}><option value={300}>300</option><option value={1000}>1000</option><option value={2000}>2000</option></select></label>
          </div>
        </div>
        <p className="panel-hint">Showing the newest {filteredEvents.length}{callerFilter !== "all" ? ` ${callerFilter}` : ""} of {events.length} fetched calls. Buried callers may need a higher Load; use the Callers table above for complete counts.</p>
        <div className="llm-table-wrap"><table className="llm-table">
          <thead><tr><th>When</th><th>Caller</th><th>Kind</th><th>Backend</th><th>Model</th><th>Role</th><th className="num">Chars</th><th className="num">Latency (ms)</th><th>Outcome</th><th>Digest<Hint text={HINTS.digest} label="Digest"/></th></tr></thead>
          <tbody>
            {filteredEvents.map((e, i) => <tr key={i} className={e.kind === "health" ? "llm-health" : ""}>
              <td><span className="tip" tabIndex={0} data-tip={e.ts ? new Date(e.ts * 1000).toLocaleString() : "unknown"} title={e.ts ? new Date(e.ts * 1000).toLocaleString() : ""}>{fmtAgo(e.ts)}</span></td>
              <td>{e.proc}</td>
              <td>{e.kind}{e.attempt > 1 ? ` #${e.attempt}` : ""}</td>
              <td>{e.backend}</td>
              <td className="llm-mono">{e.model}</td>
              <td>{e.role || "—"}</td>
              <td className="num">{e.chars}</td>
              <td className="num">{e.ms}</td>
              <td><Badge tone={e.outcome === "ok" ? "ok" : e.outcome === "empty" ? "stale" : "danger"}>{e.outcome}</Badge></td>
              <td className="llm-mono" title={e.detail || ""}>{e.digest}</td>
            </tr>)}
            {!filteredEvents.length && <tr><td colSpan="10"><Empty title="No calls to show" detail={callerFilter === "all" ? "Generation calls appear here as engram sends them." : `No ${callerFilter} calls in the fetched window — try a higher Load.`}/></td></tr>}
          </tbody>
        </table></div>
      </section>
    </>;
  }

  return <div className="page-content">
    <div className="llm-refresh-bar">
      <span className="refresh-state"><i className={`dot ${paused ? "unindexed" : "indexed"}`}/>{paused ? "Auto-refresh paused" : "Refreshes every 5 seconds"}</span>
      <button className="action-button" aria-pressed={paused} onClick={() => setPaused(p => !p)}>{paused ? "Resume" : "Pause"}</button>
    </div>
    {pendingSection}
    {auditSections}
  </div>;
}

// The API answers {"detail": "graph unavailable: <why>"}; show the why, not the JSON.
function graphReason(text) {
  try {const detail = JSON.parse(text)?.detail; if (typeof detail === "string") return detail.replace(/^graph unavailable: /, "");} catch (e) {/* not JSON */}
  return text || "Unavailable";
}

function SystemPage() {
  const [health, setHealth] = useState(null);
  const [stats, setStats] = useState(null);
  const [vector, setVector] = useState(null);
  const [skills, setSkills] = useState(null);
  const [err, setErr] = useState("");
  // Health drives the whole page, so its failure is a hard error with retry; the
  // other probes are supplementary and degrade quietly to "Unavailable".
  const load = useCallback(() => {
    setErr("");
    api("/api/health").then(setHealth).catch(e => setErr(e.message));
    // The whole install: every store, one total per distinct scope. A 503 carries the reason
    // ("graph unavailable: ..."); only a 200 is "Healthy".
    api("/api/graph/stats?scope=all").then(data => setStats({ok: true, data})).catch(e => setStats({ok: false, reason: graphReason(e.message)}));
    api("/api/vector/stats").then(setVector).catch(() => setVector(null));
    api("/api/skills").then(setSkills).catch(() => setSkills({installed: []}));
  }, []);
  useEffect(() => {load();}, [load]);
  if (err) return <div className="page-content"><InlineError message={err} onRetry={load}/></div>;
  if (!health) return <Spinner label="Checking Engram services…"/>;
  const services = [["Generation", health.generate, health.backend], ["Embeddings", health.embed, health.embed_dim ? `${health.embed_dim} dimensions` : "Unavailable"], [`Graph · ${stats?.data?.addon || health.graph || "unknown"}`, stats ? stats.ok : null, !stats ? "Checking…" : stats.ok ? `${stats.data.totals.entities} entities · ${stats.data.totals.facts} facts · ${stats.data.totals.episodes} episodes` : stats.reason], vector?.addon && vector.addon !== "qdrant" ? [`Vector · ${vector.addon}`, null, "Served by the Rust indexers and recall; no service to probe.", "Embedded"] : ["Qdrant", vector?.reachable, vector?.reachable ? `${vector.points} points` : "Unavailable"]];
  return <div className="page-content"><div className="service-grid">{services.map(([name, ok, detail, idle]) => <div className="service-card" key={name}><div className="card-head"><span className="card-title"><HeartPulse size={18}/>{name}</span><Badge tone={ok === null ? "neutral" : ok ? "ok" : "danger"}>{ok === null ? (idle || "Checking") : ok ? "Healthy" : "Down"}</Badge></div><p>{detail}</p></div>)}</div><section className="panel"><div className="section-heading"><h3>Installed skills</h3><span>{skills?.installed?.length || 0} available</span></div><div className="skills-grid">{skills ? skills.installed.map(skill => <div key={skill.name}><strong>/{skill.name}</strong><p>{skill.description}</p></div>) : <Spinner/>}</div></section></div>;
}

function ModelsPage() {
  const [status, setStatus] = useState(null);
  const [error, setError] = useState("");
  const load = () => {setStatus(null); setError(""); api("/api/atlas/models").then(setStatus).catch(error => setError(error.message));};
  useEffect(load, []);
  if (error) return <div className="page-content"><Notice>{error}</Notice><button className="action-button" onClick={load}>Retry probe</button></div>;
  if (!status) return <Spinner label="Probing configured models…"/>;
  return <div className="page-content model-page"><div className="section-heading"><div><span className="eyebrow">Model assignments</span><h3>Reasoning and retrieval health</h3></div><button className="action-button" onClick={load}><RefreshCw size={15}/>Refresh</button></div><Notice tone="info">A reachable server is not enough: embedding dimensions must match the active index. Probes are cached for 15 seconds.</Notice><div className="model-grid">{status.models.map(item => <article className="model-card" key={item.role}><div className="section-heading"><div><span className="eyebrow">{item.role}</span><h3>{item.configuredModel}</h3></div><Badge tone={item.reachable === true ? "ok" : item.reachable === false ? "danger" : "neutral"}>{item.reachable === true ? "Healthy" : item.reachable === false ? "Unavailable" : "Not probed"}</Badge></div><dl className="metadata"><div><dt>Provider</dt><dd>{item.provider}</dd></div><div><dt>Endpoint</dt><dd>{item.endpoint || "provider default"}</dd></div><div><dt>Observed</dt><dd>{item.observedModel || "—"}</dd></div>{item.role === "embedding" && <div><dt>Dimension</dt><dd>{item.observedDimension || "—"} / expected {item.expectedDimension || "—"}</dd></div>}<div><dt>Latency</dt><dd>{item.latencyMs ? `${item.latencyMs} ms` : "—"}</dd></div></dl>{item.error && <Notice>{item.error}</Notice>}</article>)}</div><RecommendedModels/></div>;
}

// The catalog is served by the API (engram-config::recommended_embedders) rather
// than hardcoded here. Two hand-maintained copies had already drifted in wording,
// and nothing pinned the JS one.
function RecommendedModels() {
  const [models, setModels] = useState(null);
  useEffect(() => {api("/api/atlas/models/recommended").then(setModels).catch(() => setModels([]));}, []);
  if (!models || !models.length) return null;
  return <section className="panel recommendation-panel"><div className="section-heading"><h3>Embedding models to evaluate</h3><span>Each model needs its own index generation</span></div><div className="recommendation-grid">{models.map(model => <div key={model.id}><div className="rec-head"><strong>{model.label}</strong><Badge>{model.dimension}D</Badge></div><p>{model.use_case}</p></div>)}</div></section>;
}

function ConfigPage() {
  const [data, setData] = useState(null);
  const [draft, setDraft] = useState(null);
  const [preview, setPreview] = useState(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  // Switching the graph add-on is confirmed in the page and again by the server
  // (`confirm_graph_switch` must name the target); reset whenever the choice changes.
  const [confirmSwitch, setConfirmSwitch] = useState(false);
  // keepPreview: a save sets the result banner and THEN reloads; without this the
  // reload cleared it, so "Saved. Backup: ..." and -- far worse -- the "rebuild
  // before relying on recall" warning flashed once and vanished.
  const load = (keepPreview = false) => {setError(""); return api("/api/atlas/config").then(result => {setData(result); setDraft(result.editable); setConfirmSwitch(false); if (!keepPreview) setPreview(null);}).catch(error => setError(error.message));};
  useEffect(() => {load();}, []);
  const update = (section, key, value) => setDraft(current => section ? {...current, [section]: {...current[section], [key]: value}} : {...current, [key]: value});
  // <input type="number"> always hands back a STRING, and the Rust API models
  // timeout_seconds/dim as integers -- so the one field the user edited was the
  // one that failed deserialization with an opaque 422 before validation ran.
  // Empty stays empty (0 would be rejected as "must be positive", which is true
  // but confusing while still typing).
  const updateNumber = (section, key, raw) => update(section, key, raw === "" ? "" : Number(raw));
  const validate = async () => {if (data?.error || data?.readOnly) return; try {setError(""); setPreview({...await api("/api/atlas/config/validate", {method: "POST", headers: {"Content-Type": "application/json"}, body: JSON.stringify({config: draft})}), saved: false});} catch (error) {setError(error.message);}};
  const switching = Boolean(data) && Boolean(draft) && draft.graph.backend !== data.editable.graph.backend;
  const save = async () => {if (data.error || data.readOnly || (switching && !confirmSwitch)) return; setSaving(true); try {const result = await api("/api/atlas/config", {method: "PUT", headers: {"Content-Type": "application/json"}, body: JSON.stringify({revision: data.revision, config: draft, ...(switching ? {confirm_graph_switch: draft.graph.backend} : {})})}); await load(true); setPreview({...result, saved: true});} catch (error) {setError(error.message);} finally {setSaving(false);}};
  if (error) return <div className="page-content"><Notice>{error}</Notice></div>;
  if (!data || !draft) return <Spinner label="Loading configuration…"/>;
  // A config Rust refuses to load carries `error` (or readOnly): the editor would show
  // defaults for the broken block, so it must not offer to validate or save over it.
  const blocked = Boolean(data.error) || Boolean(data.readOnly);
  // The graph add-on select. Offered: every row this build contains, every row a
  // feature can build (install.sh rebuilds with it), and the one the file selects.
  // Without `graphAddons` (the Python fallback, or a Rust API that predates the
  // field) only the current value is shown, disabled.
  const graphAddons = Array.isArray(data.graphAddons) ? data.graphAddons : null;
  const graphRows = graphAddons ? graphAddons.filter(row => row.compiled || row.feature || row.selected) : [];
  const graphKnown = new Set(graphRows.map(row => row.name));
  const graphLabel = row => row.compiled ? row.name : row.feature ? `${row.name} (not built: needs install.sh)` : `${row.name} (not available in this version)`;
  const graphTarget = graphRows.find(row => row.name === draft.graph.backend);
  const graphFrom = data.editable.graph.backend;
  return <div className="page-content config-page"><span className="eyebrow">Configuration</span><h2>Models and retrieval</h2>{data.error && <Notice tone="danger">engram.yaml does not load: {data.error}. The form below shows defaults, not your file; fix the file by hand. Validate and Save are disabled until it loads.</Notice>}<Notice tone="info">Saved changes keep a local backup, use revision protection, and never expose secrets. Model-process restarts are required after saving.</Notice><section className="panel config-form"><div className="section-heading"><h3>{data.path}</h3><Badge>Revision {data.revision}</Badge></div><label>Generation backend<select value={draft.backend} onChange={event => update(null, "backend", event.target.value)}><option value="llama_cpp">llama.cpp</option><option value="ollama">Ollama</option><option value="claude">Claude CLI</option><option value="ccg">cc-gateway</option></select></label><h3>Reasoning model</h3><label>OpenAI-compatible endpoint<input value={draft.llama_cpp.url} onChange={event => update("llama_cpp", "url", event.target.value)} placeholder="http://host:port/v1"/></label><label>Model alias<input value={draft.llama_cpp.model} onChange={event => update("llama_cpp", "model", event.target.value)}/></label><label>Timeout seconds<input type="number" min="1" value={draft.llama_cpp.timeout_seconds} onChange={event => updateNumber("llama_cpp", "timeout_seconds", event.target.value)}/></label><h3>Embedding model</h3><label>Provider<select value={draft.embed.provider} onChange={event => update("embed", "provider", event.target.value)}><option value="llama_cpp">llama.cpp / OpenAI-compatible</option><option value="ollama">Ollama</option><option value="fastembed">FastEmbed</option></select></label><label>Embedding endpoint<input value={draft.embed.url} onChange={event => update("embed", "url", event.target.value)} placeholder="http://host:port/v1"/></label><label>Model alias<input value={draft.embed.model} onChange={event => update("embed", "model", event.target.value)}/></label><label>Vector dimension<input type="number" min="1" value={draft.embed.dim} onChange={event => updateNumber("embed", "dim", event.target.value)}/></label><h3>Graph recall</h3><label>Graph add-on<select value={draft.graph.backend} disabled={!graphAddons || blocked} onChange={event => {update("graph", "backend", event.target.value); setConfirmSwitch(false);}}>{graphRows.map(row => <option key={row.name} value={row.name} title={row.summary}>{graphLabel(row)}</option>)}{(!graphAddons || !graphKnown.has(graphFrom)) && <option value={graphFrom}>{graphFrom}</option>}</select></label>{!graphAddons && <Notice tone="info">Restart engram-api to change the graph add-on: the running API does not offer the choice.</Notice>}{switching && <Notice tone="danger">Switching the graph add-on from <b>{graphFrom}</b> to <b>{draft.graph.backend}</b>. Nothing is copied between graphs: the old graph is left untouched, and the new one is whatever it already holds (the built-in SQLite graph starts empty until the daemon syncs). Restart engram-api and the daemon after saving.{graphTarget && !graphTarget.compiled && ` ${draft.graph.backend} is not built into this engram: the switch takes effect after install.sh rebuilds with feature ${graphTarget.feature}; until then the graph leg is off.`}<label className="confirm-switch"><input type="checkbox" checked={confirmSwitch} onChange={event => setConfirmSwitch(event.target.checked)}/> I understand, switch to {draft.graph.backend}</label></Notice>}<div className="form-actions"><button className="action-button" onClick={validate} disabled={blocked}>Validate change</button><button className="action-button primary" onClick={save} disabled={saving || blocked || (switching && !confirmSwitch)}>{saving ? "Saving…" : "Save configuration"}</button></div></section>{preview && <Notice tone={preview.requiresReindex ? "warning" : "info"}>{[preview.saved ? `Saved. Backup: ${preview.backup}` : "Configuration is valid.", preview.requiresReindex ? "Embedding space changed: rebuild Qdrant and Neo4j before relying on recall." : "No index migration is required.", ...(preview.warnings || [])].join(" ")}</Notice>}<section className="panel"><div className="section-heading"><h3>Full configuration</h3><Badge>Secrets redacted</Badge></div><pre className="config-json">{JSON.stringify(data.config, null, 2)}</pre></section></div>;
}

// Stores under the projects dir that no tenant claims: refused by recall, the indexer and the graph,
// so they appear nowhere else. Read-only; the hint says how to assign one (CONFIG.md, Tenants).
function UnassignedStores() {
  const [data, setData] = useState(null);
  const [error, setError] = useState("");
  useEffect(() => {api("/api/atlas/unassigned-stores").then(setData).catch(error => setError(error.message));}, []);
  if (error) return <Notice>Could not list unassigned stores: {error}</Notice>;
  if (!data || !data.enabled) return null;
  return <section className="panel unassigned-stores">
    <div className="section-heading"><h3>Unassigned stores<Hint text={HINTS.unassigned} label="Unassigned stores"/></h3><Badge tone={data.count ? "stale" : "indexed"}>{data.count}</Badge></div>
    {data.count === 0
      ? <p className="panel-hint">Every memory store under the projects directory belongs to a tenant.</p>
      : <>
        <p className="panel-hint">{data.count} {data.count === 1 ? "store has" : "stores have"} no tenant ({data.memories} {data.memories === 1 ? "memory" : "memories"} in total). Recall, indexing and the graph skip {data.count === 1 ? "it" : "them"} on a tenanted install. {data.hint}</p>
        <div className="llm-table-wrap"><table className="llm-table">
          <thead><tr><th>Store</th><th className="num">Memories</th><th>Last modified</th></tr></thead>
          <tbody>{data.stores.map(store => <tr key={store.slug}>
            <td><span className="llm-mono">{store.slug}</span></td>
            <td className="num">{store.count}</td>
            <td>{store.modified ? <span className="tip" tabIndex={0} data-tip={new Date(store.modified * 1000).toLocaleString()} title={new Date(store.modified * 1000).toLocaleString()}>{fmtAgo(store.modified)}</span> : "—"}</td>
          </tr>)}</tbody>
        </table></div>
      </>}
  </section>;
}

function TenantsPage() {
  const [data, setData] = useState(null);
  const [error, setError] = useState("");
  const load = () => {setData(null); setError(""); api("/api/atlas/tenants").then(setData).catch(error => setError(error.message));};
  useEffect(load, []);
  if (error) return <div className="page-content"><Notice>{error}</Notice><button className="action-button" onClick={load}>Retry</button></div>;
  if (!data) return <Spinner label="Loading tenants…"/>;
  if (!data.enabled) return <div className="page-content"><span className="eyebrow">Tenants</span><h2>Identity boundaries</h2><Empty title="Tenancy not configured" detail="This install runs untenanted — every memory store shares one collection and Graphiti's 'canonical' group. Add a tenants: block to engram.yaml to partition identities."/></div>;
  return <div className="page-content tenant-page">
    <div className="section-heading"><div><span className="eyebrow">Tenants</span><h3>{data.tenants.length} configured{data.wiki?.effective === false ? "" : ` · wiki suffix ${data.suffix}`}</h3></div><button className="action-button" onClick={load}><RefreshCw size={15}/>Refresh</button></div>
    <Notice tone="info">A tenant is one agent's world: the memory stores it owns, the vault it reads, and the Qdrant collections and Graphiti group it writes. Shown read-only — edit the tenants: block in engram.yaml to change it.</Notice>
    {data.wiki && <Notice tone={data.wiki.problem ? "warning" : "info"}>Wiki add-on: {data.wiki.raw ? `addons.wiki is ${data.wiki.raw}` : "state unknown"}, {data.wiki.effective ? "on for the tenants marked on below" : "off for every tenant"}. Shown read-only — set addons.wiki in engram.yaml; it is on only for a tenant that declares a vault.{data.wiki.problem ? ` ${data.wiki.problem}.` : ""}</Notice>}
    <div className="tenant-grid">{data.tenants.map(tenant => <article className="tenant-card" key={tenant.name}>
      <div className="section-heading"><div><span className="eyebrow">{tenant.graph_group}</span><h3>{tenant.label}</h3></div><Badge>{tenant.count} {tenant.count === 1 ? "memory" : "memories"}</Badge></div>
      <dl className="metadata">
        <div><dt>Vault</dt><dd className="llm-mono">{tenant.vault || "—"}</dd></div>
        <div><dt>Memory collection</dt><dd className="llm-mono">{tenant.memory_collection}</dd></div>
        <div><dt>Wiki collection</dt><dd className="llm-mono">{tenant.wiki === false ? "off" : tenant.wiki_collection}</dd></div>
        {tenant.wiki !== undefined && <div><dt>Wiki</dt><dd>{tenant.wiki ? "on" : "off"}</dd></div>}
        <div><dt>Graph group</dt><dd className="llm-mono">{tenant.graph_group}</dd></div>
        <div><dt>Agent subtree</dt><dd className="llm-mono">{tenant.agent_subtree}</dd></div>
        <div><dt>Section facts</dt><dd>{tenant.extract_facts ? "extracted" : "off"}</dd></div>
      </dl>
      <div className="tenant-slugs"><span>Stores<Hint text={HINTS.slug} label="Store"/></span>{tenant.slugs.length ? tenant.slugs.map(slug => <Badge key={slug} tone="neutral">{slug}</Badge>) : <em>none</em>}</div>
      {tenant.wiki_url && <a className="action-button" href={tenant.wiki_url} target="_blank" rel="noopener noreferrer"><ExternalLink size={15}/>Open wiki</a>}
    </article>)}</div>
    <UnassignedStores/>
  </div>;
}

// Registry kinds in display order, with how engram.yaml picks among them.
const ADDON_KINDS = [
  ["graph", "Graph", "Exactly one is selected, by addons.graph (graph.backend is still read as an alias)."],
  ["wiki", "Wiki", "On where addons.wiki allows it and the tenant declares a vault."],
  ["vector", "Vector index", "Serves the vector leg while vector_store.enabled is on; addons.vector picks Qdrant (default) or the embedded SQLite store."],
  ["embed", "Embeddings", "The provider is selected by embed.provider; onnx is the engram-embed server (a Cargo feature), which no key selects."],
  ["llm", "Model backend", "Selected by the top-level backend: key."],
  ["agent", "Agent clients", "The agents engram wires its hooks and MCP into; there is no selection key. Connected is read from each client's own config files."],
  ["rerank", "Reranker", "Off unless addons.rerank selects it; re-scores the fused recall candidates (rerank: block)."],
  ["sync", "Store sync", "Off unless addons.sync: git (plus a sync: block with a remote)."],
];

function addonState(addon) {
  if (!addon.compiled) return ["Not built", "stale"];
  if (addon.kind === "agent") {
    if (addon.connected === true) return ["Connected", "ok"];
    if (addon.connected === false) return ["Not connected", "stale"];
    return ["Not detected", "neutral"];
  }
  if (addon.selected === true) return ["In use", "ok"];
  if (addon.selected === false) return ["Available", "neutral"];
  return ["Built", "neutral"];
}

function AddonCard({addon}) {
  const [label, tone] = addonState(addon);
  return <article className={`tenant-card addon-card ${addon.selected || addon.connected ? "addon-selected" : ""}`}>
    <div className="section-heading"><div><span className="eyebrow">{addon.kind}</span><h3 className="llm-mono">{addon.name}</h3></div><Badge tone={tone}>{label}</Badge></div>
    <p className="addon-summary">{addon.summary}</p>
    <dl className="metadata">
      <div><dt>Contract<Hint text={HINTS.addonContract} label="Contract"/></dt><dd>v{addon.contract_version}</dd></div>
      <div><dt>Cargo feature<Hint text={HINTS.addonBuilt} label="Built"/></dt><dd>{addon.feature || "— (always built)"}</dd></div>
      {addon.wiring && <div><dt>Wired<Hint text={HINTS.addonConnected} label="Wired"/></dt><dd>{Object.entries(addon.wiring).map(([piece, present]) => `${piece} ${present ? "✓" : "✗"}`).join(" · ")}</dd></div>}
      {addon.aliases.length > 0 && <div><dt>Aliases</dt><dd>{addon.aliases.join(", ")}</dd></div>}
      <div><dt>Services</dt><dd>{addon.services.length ? addon.services.map(s => `${s.name} (${s.config_key})`).join(", ") : "none"}</dd></div>
      {addon.install_deps.length > 0 && <div><dt>Installs</dt><dd>{addon.install_deps.map(d => d.type === "uv_venv" ? `uv venv ${d.dir}` : `${d.type} ${d.file || d.dir || ""}`.trim()).join(", ")}</dd></div>}
    </dl>
    {addon.capabilities.length > 0 && <div className="tenant-slugs"><span>Capabilities</span>{addon.capabilities.map(c => <Badge key={c}>{c}</Badge>)}</div>}
  </article>;
}

function AddonsPage() {
  const [data, setData] = useState(null);
  const [error, setError] = useState("");
  const load = () => {setData(null); setError(""); api("/api/atlas/addons").then(setData).catch(error => setError(error.message));};
  useEffect(load, []);
  if (error) return <div className="page-content"><InlineError message={error} onRetry={load}/></div>;
  if (!data) return <Spinner label="Loading add-ons…"/>;
  if (!data.available) return <div className="page-content"><span className="eyebrow">Add-ons</span><h2>Add-on registry</h2><Notice>{data.warning}</Notice><button className="action-button" onClick={load}><RefreshCw size={15}/>Retry</button></div>;
  const addons = data.addons;
  const built = addons.filter(a => a.compiled).length;
  const inUse = addons.filter(a => a.selected === true).length;
  const known = new Set(ADDON_KINDS.map(([kind]) => kind));
  const kinds = [...ADDON_KINDS, ...[...new Set(addons.map(a => a.kind))].filter(k => !known.has(k)).map(k => [k, k, ""])];
  const cards = [
    {label: "Registered", value: addons.length, tone: "indexed"},
    {label: "Kinds", value: kinds.filter(([kind]) => addons.some(a => a.kind === kind)).length, tone: "indexed"},
    {label: "Built into this install", value: built, tone: built === addons.length ? "indexed" : "stale", hint: HINTS.addonBuilt},
    {label: "In use", value: inUse, tone: "indexed"},
  ];
  const cfg = data.config;
  return <div className="page-content tenant-page">
    <div className="section-heading"><div><span className="eyebrow">Add-ons · registry v{data.registry_version}</span><h3>{addons.length} add-ons in {cards[1].value} kinds</h3></div><button className="action-button" onClick={load}><RefreshCw size={15}/>Refresh</button></div>
    <div className="metric-grid">{cards.map(card => <div className="metric-card" key={card.label}><i className={`dot ${card.tone}`}/><span>{card.label}{card.hint && <Hint text={card.hint} label={card.label}/>}</span><strong>{card.value}</strong></div>)}</div>
    <Notice tone="info">What the installed binaries ({data.binary}) were built with, and what engram.yaml selects. Shown read-only: change the selection in engram.yaml or on the Configuration page, and rebuild with install.sh to add a Cargo-feature add-on.</Notice>
    {cfg && !cfg.loaded && <Notice>engram.yaml does not load ({cfg.path}): {cfg.error}. Nothing is marked as in use.</Notice>}
    {cfg?.graph && <Notice tone="info">Graph: {cfg.graph.addon || `unknown add-on "${cfg.graph.raw}"`} (set by {cfg.graph.source === "graph_backend" ? "graph.backend" : cfg.graph.source === "addons" ? "addons.graph" : cfg.graph.source === "env" ? "ENGRAM_GRAPH_BACKEND" : "the default"}){cfg.graph.ignored_graph_backend ? `; graph.backend: ${cfg.graph.ignored_graph_backend} is ignored` : ""}. Wiki: addons.wiki is {cfg.wiki?.raw ?? "unknown"}, {cfg.wiki?.effective ? `on for ${Object.values(cfg.wiki.tenants || {}).filter(Boolean).length} of ${Object.keys(cfg.wiki.tenants || {}).length} tenants` : "off"}{cfg.wiki?.problem ? `. ${cfg.wiki.problem}` : ""}.</Notice>}
    {cfg?.rerank && <Notice tone="info">Reranker: addons.rerank is {cfg.rerank.raw}{cfg.rerank.source === "default" ? " (the default)" : ""}, {cfg.rerank.effective ? `reranking the top ${cfg.rerank.candidates} candidates${cfg.rerank.min_score != null ? `, dropping scores below ${cfg.rerank.min_score}` : ""}` : "recall is not reranked"}{cfg.rerank.problem ? `. ${cfg.rerank.problem}` : ""}.</Notice>}
    {cfg?.unknown_keys?.length > 0 && <Notice>Unknown keys under addons: {cfg.unknown_keys.join(", ")} (this build ignores them).</Notice>}
    {cfg?.sync?.problem && <Notice>{cfg.sync.problem}</Notice>}
    {kinds.map(([kind, title, detail]) => {
      const rows = addons.filter(a => a.kind === kind);
      if (!rows.length) return null;
      return <section className="addon-kind" key={kind}>
        <div className="section-heading"><div><span className="eyebrow">{kind}</span><h3>{title} · {rows.length}</h3></div>{detail && <span>{detail}</span>}</div>
        <div className="tenant-grid addon-grid">{rows.map(addon => <AddonCard key={`${addon.kind}/${addon.name}`} addon={addon}/>)}</div>
      </section>;
    })}
  </div>;
}

// ---- Recall health: what the `log` observe add-on records about every recall. ----
const RECALL_WINDOWS = [["1h", "Last hour"], ["6h", "Last 6 hours"], ["24h", "Last 24 hours"], ["7d", "Last 7 days"]];
const LEG_LABELS = {keyword: "Keyword", vector: "Vector", graph: "Graph"};
const pct = value => value == null ? "—" : `${(value * 100).toFixed(value > 0 && value < 0.1 ? 1 : 0)}%`;
const ms = value => value == null ? "—" : value >= 1000 ? `${(value / 1000).toFixed(1)} s` : `${Math.round(value)} ms`;

function RecallSeries({series, bucket}) {
  const top = Math.max(1, ...series.map(point => point.recalls));
  const label = point => new Date(point.ts * 1000).toLocaleString([], bucket >= 86400 ? {month: "short", day: "numeric"} : {month: "short", day: "numeric", hour: "2-digit", minute: "2-digit"});
  return <div className="recall-series" role="img" aria-label={`Recalls per ${bucket >= 3600 ? `${bucket / 3600} h` : `${bucket / 60} min`}, degraded ones highlighted`}>
    {series.map(point => <div className="recall-bar" key={point.ts} title={`${label(point)}: ${point.recalls} recalls, ${point.degraded} with a timeout or error`}>
      <span className="recall-bar-ok" style={{height: `${((point.recalls - point.degraded) / top) * 100}%`}}/>
      <span className="recall-bar-bad" style={{height: `${(point.degraded / top) * 100}%`}}/>
    </div>)}
  </div>;
}

function RecallHealthPage() {
  const [range, setRange] = useState("24h");
  const [data, setData] = useState(null);
  const [error, setError] = useState("");
  const load = useCallback(() => {setData(null); setError(""); api(`/api/atlas/recall-health?window=${encodeURIComponent(range)}`).then(setData).catch(error => setError(error.message));}, [range]);
  useEffect(load, [load]);
  const picker = <label className="filter-control"><Gauge size={15}/><select value={range} onChange={event => setRange(event.target.value)} aria-label="Time window">{RECALL_WINDOWS.map(([id, text]) => <option key={id} value={id}>{text}</option>)}</select></label>;
  if (error) return <div className="page-content"><InlineError message={error} onRetry={load}/></div>;
  if (!data) return <Spinner label="Loading recall health…"/>;
  if (!data.available) return <div className="page-content tenant-page">
    <div className="section-heading"><div><span className="eyebrow">Recall health</span><h3>No recall telemetry</h3></div>{picker}</div>
    <Notice tone="info">{data.hint}</Notice>
    {data.skipped_lines > 0 && <Notice>{data.skipped_lines} lines in the log were not readable records.</Notice>}
    <button className="action-button" onClick={load}><RefreshCw size={15}/>Retry</button>
  </div>;
  const vector = data.legs.vector;
  const slow = vector.timeout_rate != null && vector.timeout_rate >= 0.2;
  const unknownBad = data.floor.unknown_rate != null && data.floor.unknown_rate >= 0.3;
  const cards = [
    {label: "Recalls", value: data.recalls, tone: "indexed"},
    {label: "Per hour", value: data.per_hour, tone: "indexed"},
    {label: "Vector timeouts", value: pct(vector.timeout_rate), tone: slow ? "stale" : "indexed", hint: HINTS.recallTimeout},
    {label: "Floor unknown", value: pct(data.floor.unknown_rate), tone: unknownBad ? "stale" : "indexed", hint: HINTS.recallUnknown},
    {label: "Total p95", value: ms(data.total_ms.p95), tone: "indexed"},
    {label: "Hook budget hit", value: data.outcomes.timeout, tone: data.outcomes.timeout ? "stale" : "indexed"},
  ];
  const top = data.top_failure;
  return <div className="page-content tenant-page">
    <div className="section-heading"><div><span className="eyebrow">Recall health · {data.window}</span><h3>{data.recalls} recalls, {data.per_hour} per hour</h3></div>
      <div className="llm-refresh-bar">{picker}<button className="action-button" onClick={load}><RefreshCw size={15}/>Refresh</button></div></div>
    <div className="metric-grid recall-cards">{cards.map(card => <div className="metric-card" key={card.label}><i className={`dot ${card.tone}`}/><span>{card.label}{card.hint && <Hint text={card.hint} label={card.label}/>}</span><strong>{card.value}</strong></div>)}</div>
    {slow && <Notice>The vector leg timed out on {pct(vector.timeout_rate)} of the recalls where it ran. Those recalls were answered by the keyword and graph legs alone, with no cosine for the relevance floor.</Notice>}
    {top && <Notice tone={top.status === "timeout" || top.status === "error" ? "warning" : "info"}>Most common failure: {top.leg === "recall" ? "the whole recall" : `the ${top.leg} leg`} — {top.status}{top.reason && top.reason !== top.status ? ` (${top.reason})` : ""}, {top.count} time{top.count === 1 ? "" : "s"} ({pct(top.share)} of recalls).</Notice>}
    <section className="panel recall-panel">
      <div className="sub-heading"><h4>Recalls over time</h4><span className="recall-legend"><i className="dot indexed"/>clean<i className="dot stale"/>a leg timed out or failed</span></div>
      <RecallSeries series={data.series} bucket={data.bucket_seconds}/>
    </section>
    <div className="sub-heading"><h4>Per leg<Hint text={HINTS.recallRuns} label="Per leg"/></h4></div>
    <div className="llm-table-wrap"><table className="llm-table">
      <thead><tr><th>Leg</th><th className="num">Runs</th><th className="num">p50</th><th className="num">p95</th><th className="num">Timeouts</th><th className="num">Errors</th><th className="num">Skipped</th><th className="num">Disabled</th><th className="num">Avg hits</th></tr></thead>
      <tbody>{Object.entries(data.legs).map(([name, leg]) => <tr key={name}>
        <td>{LEG_LABELS[name] || name}</td><td className="num">{leg.runs}</td><td className="num">{ms(leg.p50_ms)}</td><td className="num">{ms(leg.p95_ms)}</td>
        <td className="num">{leg.status.timeout ? <Badge tone="stale">{leg.status.timeout} · {pct(leg.timeout_rate)}</Badge> : 0}</td>
        <td className="num">{leg.status.error ? <Badge tone="danger">{leg.status.error} · {pct(leg.error_rate)}</Badge> : 0}</td>
        <td className="num">{leg.status.skipped}</td><td className="num">{leg.status.disabled}</td><td className="num">{leg.avg_hits ?? "—"}</td>
      </tr>)}</tbody>
    </table></div>
    <div className="sub-heading"><h4>Failures</h4></div>
    {data.failures.length ? <div className="llm-table-wrap"><table className="llm-table">
      <thead><tr><th>Where</th><th>Status</th><th>Reason</th><th className="num">Count</th><th className="num">Share of recalls</th></tr></thead>
      <tbody>{data.failures.map(f => <tr key={`${f.leg}/${f.status}/${f.reason}`}><td>{f.leg === "recall" ? "whole recall" : LEG_LABELS[f.leg] || f.leg}</td><td>{f.status}</td><td className="llm-mono">{f.reason}</td><td className="num">{f.count}</td><td className="num">{pct(f.share)}</td></tr>)}</tbody>
    </table></div> : <Notice tone="info">No leg timed out or failed in this window.</Notice>}
    <dl className="metadata recall-meta">
      <div><dt>By source</dt><dd>{Object.entries(data.sources).map(([source, count]) => `${source} ${count}`).join(" · ")}</dd></div>
      <div><dt>Floor decisions<Hint text={HINTS.recallUnknown} label="Floor decisions"/></dt><dd>{data.floor.recalls ? `${data.floor.kept} kept · ${data.floor.dropped} dropped · ${data.floor.unknown} unknown (${pct(data.floor.unknown_rate)}) over ${data.floor.recalls} recalls` : "the relevance floor is not configured (recall.inject.min_cosine)"}</dd></div>
      <div><dt>Results without a cosine</dt><dd>{pct(data.unscored_rate)}</dd></div>
      <div><dt>Covers</dt><dd>{Math.round(data.span_seconds / 60)} min of log{data.skipped_lines > 0 ? ` · ${data.skipped_lines} unreadable lines skipped` : ""}</dd></div>
      <div><dt>Log</dt><dd className="llm-mono">{data.path}</dd></div>
    </dl>
  </div>;
}

function App() {
  const url = useUrlState();
  const [snapshot, setSnapshot] = useState(null);
  const [error, setError] = useState("");
  const [navOpen, setNavOpen] = useState(false);
  const [selected, setSelected] = useState(url.node ? {kind: "memory", id: url.node} : null);
  const [tenants, setTenants] = useState(null);
  const load = useCallback(() => {setSnapshot(null); setError(""); api(`/api/atlas/snapshot?project=${encodeURIComponent(url.project)}`).then(setSnapshot).catch(error => setError(error.message));}, [url.project]);
  useEffect(load, [load]);
  // Tenant set drives the per-tenant "Wiki" link; fetched once, non-fatal.
  useEffect(() => {api("/api/atlas/tenants").then(setTenants).catch(() => setTenants(null));}, []);
  useEffect(() => {url.setNode(selected?.kind === "memory" ? selected.id : "");}, [selected]);
  // Escape backs out of transient overlays: the mobile nav drawer first, then any
  // open inspector — so keyboard users are never trapped inside one.
  useEffect(() => {
    const onKey = event => {
      if (event.key !== "Escape") return;
      if (navOpen) setNavOpen(false);
      else if (selected) setSelected(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [navOpen, selected]);
  const locate = id => {url.setProject("all"); url.setView("atlas"); setSelected({kind: "memory", id});};
  const projects = snapshot?.projects || [];
  // The Wiki link targets the tenant owning the selected project; scope=all or an
  // unowned slug leaves it null (Navigation then routes "Wiki" to the Tenants view).
  const wikiUrl = useMemo(() => (tenants?.tenants || []).find(tenant => (tenant.slugs || []).includes(url.project))?.wiki_url || null, [tenants, url.project]);
  return <div className="app-shell">
    <Navigation view={url.view} setView={url.setView} open={navOpen} setOpen={setNavOpen} wikiUrl={wikiUrl} wikiOff={tenants?.wiki?.effective === false}/>{navOpen && <button className="nav-scrim" onClick={() => setNavOpen(false)} aria-label="Close navigation"/>}
    <main className="workspace"><WorkspaceHeader view={url.view} project={url.project} setProject={value => {url.setProject(value); setSelected(null);}} projects={projects} coverage={snapshot?.coverage} setNavOpen={setNavOpen}/>
      {error && <div className="fatal-state"><Notice>{error}</Notice><button onClick={load}><RefreshCw size={16}/>Retry</button></div>}
      {!snapshot && !error && <Spinner/>}
      {snapshot && url.view === "atlas" && <AtlasPage snapshot={snapshot} selected={selected} setSelected={setSelected}/>} 
      {snapshot && url.view === "memories" && <MemoriesPage snapshot={snapshot} selectedId={selected?.id || ""} setSelectedId={id => setSelected(id ? {kind: "memory", id} : null)}/>} 
      {snapshot && url.view === "recall" && <RecallPage onLocate={locate}/>} 
      {snapshot && url.view === "activity" && <ActivityPage snapshot={snapshot}/>}
      {snapshot && url.view === "llm" && <LlmPage/>}
      {snapshot && url.view === "tenants" && <TenantsPage/>}
      {snapshot && url.view === "addons" && <AddonsPage/>}
      {snapshot && url.view === "recall-health" && <RecallHealthPage/>}
      {snapshot && url.view === "system" && <SystemPage/>}
      {snapshot && url.view === "models" && <ModelsPage/>}
      {snapshot && url.view === "config" && <ConfigPage/>}
    </main>
  </div>;
}

createRoot(document.getElementById("root")).render(<App/>);
