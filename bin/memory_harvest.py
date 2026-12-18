#!/usr/bin/env python3
"""memory_harvest.py — local-Ollama harvester that turns conversation history
into *staged* memory candidates, with STRUCTURAL provenance.

This is stage ① of the unattended memory pipeline. It replaces the Anthropic
`claude -p` extraction in memory_agent.sh with a fully-local pass (offload pref):
it reads Claude Code session transcripts (~/.claude/projects/<slug>/*.jsonl) plus
opencode and Hermes sessions exported to <slug>/.sources/ by engram_sources.py,
extracts durable candidate facts via the LOCAL Ollama models (memory_ai), and
writes them as QUARANTINED candidates into memory/.staging/ — never directly
into recall. The downstream cron (score/quarantine -> auto-graduate) decides
what graduates.

WHY PROVENANCE IS COMPUTED FROM STRUCTURE, NOT THE LLM:
In a Claude Code transcript a *tool result* is delivered as a `user`-role
message carrying a `tool_result` content block. So "role == user" does NOT mean
"the human said it" — most user-role turns are tool/web/file output. An injected
instruction hiding in a fetched web page or a file we cat'd would therefore look
like user input. We must NOT let a model self-report where a fact came from (an
injected fact would simply lie). Instead we segment the transcript by content-
block type deterministically and only feed the model:
    U#  — genuine user-authored text   (provenance: user-direct)
    A#  — assistant's own prose         (provenance: assistant — may restate tools)
`tool_result` and `thinking` blocks are EXCLUDED from harvesting entirely — that
is the safest default and severs the injection->memory->skill path at the source.
A candidate is `user-direct` (the only skill-eligible class) iff every segment it
cites is a U# segment.

CLI:
  memory_harvest.py                    # harvest new turns in all transcripts since watermark
  memory_harvest.py --transcript F     # only this transcript (full, ignoring watermark)
  memory_harvest.py --role triage      # use a faster expert for extraction (default: distill)
  memory_harvest.py --since-all        # ignore the watermark; reprocess everything (backfill)
  memory_harvest.py --dry-run          # extract + classify but DON'T write staging files
  memory_harvest.py --max-chars N      # cap transcript text sent per model call (default 24000)
  memory_harvest.py --source codex     # harvest Codex CLI sessions instead (harvest.codex.enabled)
  memory_harvest.py --codex-stores     # list the stores Codex harvest has staged into
"""
from __future__ import annotations

import json
import os
import re
import sys
import datetime
from pathlib import Path

sys.path.insert(0, str(Path.home() / ".claude"))
import memory_ai  # shared Ollama routing + config (host, experts, timeouts)

HOME = Path.home()


def slug() -> str:
    return os.environ.get("CLAUDE_MEMORY_SLUG") or str(HOME).replace("/", "-")


PROJ_DIR = HOME / ".claude" / "projects" / slug()
MEM_DIR = PROJ_DIR / "memory"
STAGING = MEM_DIR / ".staging"
STATE_PATH = HOME / ".claude" / "logs" / "harvest" / "state.json"

VALID_TYPES = {"user", "feedback", "project", "reference"}

# ----------------------------------------------------------------------------
# Transcript parsing — deterministic segmentation by content-block type.
# ----------------------------------------------------------------------------

# Injected blocks that ride inside a user-role message but are NOT the human's
# words: <system-reminder> carries the MEMORY.md index + recalled memories, and
# <relevant-memory> is the auto-recall payload. If we don't strip these, a
# poisoned/recalled memory re-surfaces here, gets cited as a U# segment, and
# graduates as `user-direct` — a self-reinforcing injection loop. Mirrors the
# SYSREMINDER_RE strip in memory_score.human_text().
INJECTED_BLOCK_RE = re.compile(
    r"<(system-reminder|relevant-memory)\b[^>]*>.*?</\1\s*>", re.DOTALL | re.IGNORECASE)
# Any surviving injected tag FRAGMENT (opener or closer, with/without attributes)
# after stripping means the text was crafted to break the block match (e.g. an
# extra </system-reminder> to split a real block). Treat the segment as contaminated.
INJECTED_TAG_RESIDUE = re.compile(
    r"</?(system-reminder|relevant-memory)\b", re.IGNORECASE)


def _strip_injected(text: str) -> str:
    """Remove injected system-reminder / relevant-memory blocks from user text.
    Returns "" (segment dropped) if any injected tag fragment remains after the
    strip — fail-closed against tag-splitting bypasses rather than risk leaking
    injected text as user-direct."""
    cleaned = INJECTED_BLOCK_RE.sub("", text or "")
    if INJECTED_TAG_RESIDUE.search(cleaned):
        return ""
    return cleaned.strip()


def _blocks(content):
    """Normalise a message `content` into a list of (block_type, text) pairs."""
    out = []
    if isinstance(content, str):
        out.append(("text", content))
    elif isinstance(content, list):
        for b in content:
            if not isinstance(b, dict):
                continue
            bt = b.get("type")
            if bt == "text":
                out.append(("text", b.get("text", "")))
            elif bt == "tool_result":
                out.append(("tool_result", ""))      # text intentionally dropped
            elif bt == "thinking":
                out.append(("thinking", ""))          # never harvested
            elif bt == "tool_use":
                out.append(("tool_use", ""))
    return out


def segment_events(lines):
    """Turn raw JSONL lines into an ordered list of harvestable segments.

    Returns list of dicts: {id: 'U3'|'A7', kind: 'user-direct'|'assistant', text}.
    Only genuine user text and assistant prose survive; tool_result / thinking /
    tool_use / sidechain (subagent) events are dropped here, by design.
    """
    segs = []
    u = a = 0
    for line_idx, line in enumerate(lines):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        if ev.get("isSidechain"):          # subagent chatter, not the operator
            continue
        if ev.get("type") not in ("user", "assistant"):
            continue
        msg = ev.get("message") or {}
        role = msg.get("role")
        blocks = _blocks(msg.get("content"))
        has_tool_result = any(bt == "tool_result" for bt, _ in blocks)
        texts = [t.strip() for bt, t in blocks if bt == "text" and t and t.strip()]
        if role == "user":
            # A user turn carrying ANY tool_result is tool output, not the human.
            if has_tool_result or not texts:
                continue
            for t in texts:
                # Strip injected system-reminder / relevant-memory payloads so
                # recalled memories can't be re-harvested as user-direct.
                t = _strip_injected(t)
                if not t:
                    continue
                u += 1
                segs.append({"id": f"U{u}", "kind": "user-direct", "text": t, "line_idx": line_idx})
        elif role == "assistant":
            for t in texts:
                a += 1
                segs.append({"id": f"A{a}", "kind": "assistant", "text": t, "line_idx": line_idx})
    return segs


# ----------------------------------------------------------------------------
# Extraction via the local model.
# ----------------------------------------------------------------------------

EXTRACT_PROMPT = """\
You extract DURABLE, reusable facts worth remembering long-term from a developer
conversation. You are given numbered segments. U# = the human operator's own
words. A# = the assistant's words.

Return ONLY a JSON array (no prose, no code fence). Each element:
{{
  "name": "<kebab-case slug, <=6 words>",
  "type": "user|feedback|project|reference",
  "description": "<one concrete line>",
  "body": "<1-4 sentences; the fact itself>",
  "cites": ["U3","A7"],          // the segment ids that SUPPORT this fact
  "confidence": 0.0-1.0
}}

Rules:
- Save ONLY lasting facts: durable decisions, preferences/feedback, stable project
  architecture/config, infrastructure that persists, durable references.
- HARD REJECT transient/session-state — do NOT save any of these:
  * status checks: "X is running/healthy/listening/up", "port N open", "build passed"
  * momentary actions: "rebuilt/restarted/recreated/stashed X", "container recreated"
  * progress/meta: "resume checkpoint", "status update", "final state check",
    "permission denied then fixed", one-off command outputs, "did X this session".
  Save the DECISION or the DURABLE CONFIG behind an action, never the momentary status.
  If a fact would be false next week, it is NOT durable — drop it.
- `cites` MUST list the exact segment ids the fact is grounded in. Prefer U#.
- If nothing durable is present, return [].
- Be terse and STRICT — better to return [] than to save session noise. Max 6 items.

SEGMENTS:
{segments}
"""


def _render_segments(segs, max_chars):
    """Render OLDEST-first up to a char budget. Oldest-first (was newest-first) so
    the watermark can advance monotonically to the last rendered segment and the
    UN-rendered remainder is picked up next run — instead of being silently dropped
    when a dense session exceeds the budget. Returns (text, valid_ids, kept_count):
    kept_count lets the caller advance the watermark only past what was harvested."""
    kept, total = [], 0
    for s in segs:
        line = f"[{s['id']}] {s['text']}"
        if len(line) > 2000:
            line = line[:2000] + " …"
        if kept and total + len(line) > max_chars:   # always keep at least one (progress)
            break
        kept.append(s)
        total += len(line)
    return ("\n".join(f"[{s['id']}] {s['text'][:2000]}" for s in kept),
            {s["id"] for s in kept}, len(kept))


def _parse_json_array(raw):
    """Pull a JSON array out of a model response that may wrap it in fences/prose."""
    raw = raw.strip()
    raw = re.sub(r"^```[a-zA-Z]*\n?", "", raw)
    raw = re.sub(r"\n?```$", "", raw).strip()
    i, j = raw.find("["), raw.rfind("]")
    if i == -1 or j == -1 or j < i:
        return []
    try:
        data = json.loads(raw[i:j + 1])
        return data if isinstance(data, list) else []
    except Exception:
        return []


def classify_provenance(cites, valid_ids, seg_kind):
    """Deterministic provenance from cited segment ids.

    user-direct : non-empty cites AND every cited id is a valid U# segment.
    assistant   : at least one valid A# citation, none invalid.
    unverified  : cites empty or referencing ids we didn't send (model guessed).
    """
    cites = [c for c in (cites or []) if isinstance(c, str)]
    if not cites:
        return "unverified"
    if any(c not in valid_ids for c in cites):
        return "unverified"
    kinds = {seg_kind.get(c) for c in cites}
    if kinds == {"user-direct"}:
        return "user-direct"
    if "assistant" in kinds:
        return "assistant"
    return "unverified"


# ----------------------------------------------------------------------------
# Staging writer.
# ----------------------------------------------------------------------------

def _safe_name(name):
    s = re.sub(r"[^a-z0-9-]+", "-", (name or "").lower()).strip("-")
    return s or "untitled"


# Explicit skill-promotion intent in the USER's own words. When present in the session,
# a user-direct procedure memory is stamped `promote: requested` so it skips the ~3-week
# maturity wait (keeping every safety gate + the Telegram approval) — replacing the
# on-demand /memory-to-skill command.
PROMOTE_INTENT_RE = re.compile(
    r"\bmake (this|that|it) (a |into a )?skill\b|\bturn (this|that|it) into a skill\b|"
    r"\bsave (this|that|it) as a (skill|procedure|runbook)\b|\bremember .{0,40}as a (skill|procedure)\b|"
    r"\bso you can (do|run|use|repeat) (this|that|it)\b", re.IGNORECASE)


def write_candidate(cand, provenance, session_id, valid_ids, promote=False,
                    staging=None, client=None):
    staging = staging or STAGING
    typ = cand.get("type") if cand.get("type") in VALID_TYPES else "reference"
    base = _safe_name(cand.get("name"))
    fname = f"{typ}_{base}.md"
    path = staging / fname
    n = 2
    while path.exists():
        path = staging / f"{typ}_{base}-{n}.md"
        n += 1
    now = datetime.datetime.now().astimezone().isoformat(timespec="seconds")
    cites = [c for c in (cand.get("cites") or []) if c in valid_ids]
    desc = (cand.get("description") or "").replace("\n", " ").strip()
    body = (cand.get("body") or "").strip()
    # Only non-Claude clients are stamped: an absent `client` has always meant a
    # Claude Code transcript, and every existing candidate relies on that.
    client_line = f"\n  client: {client}" if client else ""
    doc = f"""---
name: {path.stem}
description: {json.dumps(desc, ensure_ascii=False)}
metadata:
  type: {typ}
harvest:
  status: quarantined
  provenance: {provenance}
  skill_eligible: {str(provenance == "user-direct").lower()}
  source_session: {session_id}{client_line}
  cites: {json.dumps(cites)}
  confidence: {float(cand.get('confidence') or 0.0):.2f}
  harvested_at: {now}
  promote: {"requested" if promote else "no"}
---

{body}

<!-- staged by memory_harvest.py — quarantined, not in recall. provenance={provenance} -->
"""
    durable_write(path, doc)
    return path


def durable_write(path, text):
    """On disk when this returns, and a power cut leaves the old file or the new one, never an
    empty or torn one: a staged candidate must be on disk before the watermark moves past the
    turns it came from, and a torn state.json reads as {} (every transcript again from byte 0)."""
    path = Path(path)
    tmp = path.with_name(f".{path.name}.tmp.{os.getpid()}")
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(text)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)
    fd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


# ----------------------------------------------------------------------------
# Watermark (per-transcript byte offset; transcripts are append-only JSONL).
# ----------------------------------------------------------------------------

def load_state():
    try:
        return json.loads(STATE_PATH.read_text())
    except Exception:
        return {"schema": 1, "files": {}}


def save_state(state):
    STATE_PATH.parent.mkdir(parents=True, exist_ok=True)
    durable_write(STATE_PATH, json.dumps(state, indent=1))


# ----------------------------------------------------------------------------

def harvest_transcript(path: Path, role: str, max_chars: int, state: dict,
                       use_watermark: bool, dry_run: bool, *, segment=None,
                       staging=None, fkey=None, session_id=None, client=None):
    """Harvest one transcript's new turns. The keyword arguments let another
    client's transcript (Codex) reuse the whole pipeline — watermark, budget,
    provenance, staging — with its own parser, store and state key."""
    segment = segment or segment_events
    fkey = fkey or path.name
    rec = state["files"].get(fkey, {}) if use_watermark else {}
    offset = int(rec.get("offset", 0)) if use_watermark else 0
    size = path.stat().st_size
    if use_watermark and offset >= size:
        return {"file": fkey, "skipped": "no new bytes", "candidates": []}

    # Read in BYTES for exact per-line offsets, so the watermark can advance to a
    # precise line boundary (never mid-line, never past un-harvested content).
    with path.open("rb") as fh:
        fh.seek(offset)
        blob = fh.read()
    blines = blob.splitlines(keepends=True)
    # 1c: a live transcript can be mid-append — a final line without a trailing
    # newline is incomplete; drop it and stop the watermark before it so both halves
    # of that event are re-read next run.
    if blines and not blines[-1].endswith((b"\n", b"\r")):
        blines = blines[:-1]
    new_lines, line_end_off, pos = [], [], offset
    for bl in blines:
        pos += len(bl)
        new_lines.append(bl.decode("utf-8", "ignore"))
        line_end_off.append(pos)          # byte offset just AFTER this line
    new_offset = pos

    segs = segment(new_lines)
    if not segs:
        if use_watermark:
            state["files"][fkey] = {"offset": new_offset}
        return {"file": fkey, "segments": 0, "candidates": []}

    rendered, valid_ids, kept_n = _render_segments(segs, max_chars)
    # 1a: advance the watermark only past the segments actually rendered/harvested.
    # If some were dropped (budget), the remainder is re-read next run (not lost).
    if kept_n < len(segs):
        watermark_off = line_end_off[segs[kept_n - 1]["line_idx"]]
    else:
        watermark_off = new_offset
    seg_kind = {s["id"]: s["kind"] for s in segs}
    session_id = session_id or path.stem

    prompt = EXTRACT_PROMPT.format(segments=rendered)
    raw = memory_ai.ollama_generate(prompt, role=role)
    cands = _parse_json_array(raw)
    # 1b: the LLM returned nothing usable AND didn't legitimately say "empty" — treat
    # as a transient failure and DON'T advance the watermark, so the window is retried
    # instead of silently discarded (truncated/garbage response, gateway hiccup).
    if not cands and "[]" not in (raw or ""):
        return {"file": fkey, "segments": len(segs),
                "error": "empty/garbage LLM response — watermark held", "candidates": []}

    # Did the user explicitly ask to make something a skill this session? (transcript-
    # level; the downstream procedure-density gate + Telegram approval ensure only a real
    # runbook actually becomes a skill, so a transcript-wide flag is safe.)
    wants_skill = any(PROMOTE_INTENT_RE.search(s["text"])
                      for s in segs if s["kind"] == "user-direct")

    results = []
    for c in cands:
        if not isinstance(c, dict) or not c.get("body"):
            continue
        # Don't even stage transient session-status noise.
        if memory_ai.is_transient_fact(c.get("name", ""), c.get("description", "")):
            continue
        prov = classify_provenance(c.get("cites"), valid_ids, seg_kind)
        promote = wants_skill and prov == "user-direct"
        out = {
            "name": c.get("name"),
            "type": c.get("type"),
            "provenance": prov,
            "cites": [x for x in (c.get("cites") or []) if x in valid_ids],
            "confidence": c.get("confidence"),
            "promote": promote,
        }
        if not dry_run:
            out["path"] = str(write_candidate(c, prov, session_id, valid_ids, promote=promote,
                                              staging=staging, client=client))
        results.append(out)

    if use_watermark and not dry_run:
        state["files"][fkey] = {"offset": watermark_off}   # only past harvested segments (1a)
    return {"file": fkey, "segments": len(segs), "rendered": kept_n,
            "user_direct_segs": sum(1 for s in segs if s["kind"] == "user-direct"),
            "candidates": results}


# ----------------------------------------------------------------------------
# Codex CLI sessions (--source codex).
#
# Codex keeps no per-project memory dir: every session, from any directory, lands
# in $CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl. So each session is routed
# to the store Codex recall reads it from: the engram.env pin if there is one, else
# the nearest claimed store at or above its working directory
# (engram_tenant.nearest_store_slug). Without a pin, a session under no known store
# is not harvested at all.
#
# Most rollouts on a host that uses engram are NOT conversations: `codex exec`
# runs (engram's own Codex advisor, review gates, other agents) and subagent /
# guardian-review threads. Harvesting those would encode tool prompts as facts,
# so only sessions whose session_meta `source` is listed in
# harvest.codex.sources (default: the interactive cli + IDE) and whose
# thread_source is "user" are read.
# ----------------------------------------------------------------------------

CODEX_DEFAULT_SOURCES = ("cli", "vscode")
CODEX_STATE_PREFIX = "codex/"


def codex_settings(cfg) -> dict:
    block = ((cfg.get("harvest") or {}).get("codex") or {})
    return block if isinstance(block, dict) else {}


def codex_home(cfg) -> Path:
    configured = str(codex_settings(cfg).get("home") or "").strip()
    if configured:
        return Path(os.path.expanduser(configured))
    return Path(os.environ.get("CODEX_HOME") or HOME / ".codex")


def codex_session_meta(path: Path):
    """The rollout's first record (session_meta) payload, or None."""
    try:
        with path.open("rb") as fh:
            ev = json.loads(fh.readline().decode("utf-8", "ignore"))
    except Exception:
        return None
    if ev.get("type") != "session_meta":
        return None
    meta = ev.get("payload")
    return meta if isinstance(meta, dict) else None


def codex_session_wanted(meta, sources) -> bool:
    """Interactive, top-level sessions only. `source` is a plain string for
    cli/exec/vscode and an object for subagents, so a non-string never matches."""
    if not meta:
        return False
    source = meta.get("source")
    if not isinstance(source, str) or source not in sources:
        return False
    return (meta.get("thread_source") or "user") == "user"


def _codex_texts(content):
    out = []
    for block in content if isinstance(content, list) else []:
        if isinstance(block, dict) and str(block.get("type", "")).lower() == "text":
            text = block.get("text")
            if isinstance(text, str):
                out.append(text)
    return out


def segment_codex_events(lines):
    """Codex rollout lines -> the same U#/A# segments segment_events produces.

    Only the event stream's own message records are read: `item_completed`
    UserMessage/AgentMessage (current) and `user_message`/`agent_message`
    (older Codex; a rollout carries one style or the other). The `response_item`
    copies are deliberately ignored — their user role also carries the injected
    AGENTS.md and environment context, which are not the operator's words, and
    hook output arrives there as developer messages. Tool calls, command output
    and reasoning never become segments.
    """
    segs = []
    u = a = 0
    for line_idx, line in enumerate(lines):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        if ev.get("type") != "event_msg":
            continue
        payload = ev.get("payload") or {}
        kind, texts = None, []
        if payload.get("type") == "item_completed":
            item = payload.get("item") or {}
            if item.get("type") == "UserMessage":
                kind, texts = "user-direct", _codex_texts(item.get("content"))
            elif item.get("type") == "AgentMessage":
                kind, texts = "assistant", _codex_texts(item.get("content"))
        elif payload.get("type") == "user_message":
            kind, texts = "user-direct", [payload.get("message") or ""]
        elif payload.get("type") == "agent_message":
            kind, texts = "assistant", [payload.get("message") or ""]
        for t in texts:
            t = t.strip() if isinstance(t, str) else ""
            if kind == "user-direct":
                t = _strip_injected(t)
            if not t:
                continue
            if kind == "user-direct":
                u += 1
                segs.append({"id": f"U{u}", "kind": kind, "text": t, "line_idx": line_idx})
            else:
                a += 1
                segs.append({"id": f"A{a}", "kind": kind, "text": t, "line_idx": line_idx})
    return segs


_warned_pins = set()


def codex_pinned_store():
    """The store the operator pinned in engram.env, or None.

    Read from the engram.env FILE (engram_tenant.pinned_slug), never from
    $CLAUDE_MEMORY_SLUG: the pipeline sets that variable per store while it runs.
    The slug becomes a directory under projects/, so it must be one path
    component; an invalid pin is ignored (with a warning) and routing falls back
    to the nearest store.
    """
    import engram_tenant
    pin = engram_tenant.pinned_slug()
    if pin and not engram_tenant.is_store_component(pin):
        if pin not in _warned_pins:
            _warned_pins.add(pin)
            print(f"[harvest] ignoring engram.env CLAUDE_MEMORY_SLUG={pin!r}: not a single "
                  "path component; routing Codex sessions to the nearest store",
                  file=sys.stderr)
        return None
    return pin


def codex_store_for(meta, cfg):
    """The memory store slug a Codex session belongs to, or None.

    The same rule Codex recall and the AGENTS.md save line follow: the engram.env pin,
    if any, is authoritative and takes every session, whatever its cwd; with no pin the
    nearest tenant-claimed store at or above the cwd (never $HOME or a single-component
    ancestor), and None when no store claims it.
    """
    pin = codex_pinned_store()
    if pin:
        return pin
    cwd = (meta or {}).get("cwd")
    if not isinstance(cwd, str) or not cwd.startswith("/"):
        return None
    import engram_tenant
    return engram_tenant.nearest_store_slug(cwd, cfg)


def codex_stores(state) -> list:
    """Stores Codex harvest has staged into — memory_pipeline.sh graduates each."""
    return sorted(set(state.get("codex_stores") or []))


def harvest_codex(cfg, role, max_chars, max_files, idle_min, dry_run, since_all,
                  only=None):
    """Harvest Codex rollouts; returns (summary, state, use_watermark)."""
    settings = codex_settings(cfg)
    sources = settings.get("sources") or list(CODEX_DEFAULT_SOURCES)
    max_files = int(settings.get("max_files_per_run", max_files))
    use_watermark = not since_all and only is None
    state = load_state()
    if only is not None:
        targets = [only]
    else:
        root = codex_home(cfg) / "sessions"
        targets = sorted(root.glob("**/rollout-*.jsonl"), key=lambda p: p.stat().st_mtime) \
            if root.is_dir() else []
    now_ts = datetime.datetime.now().timestamp()
    projects = HOME / ".claude" / "projects"
    if os.environ.get("ENGRAM_BIN"):
        projects = Path(os.environ["ENGRAM_BIN"]) / "projects"
    summary, processed = [], 0
    for t in targets:
        fkey = CODEX_STATE_PREFIX + t.name
        size = t.stat().st_size
        if use_watermark:
            if int(state["files"].get(fkey, {}).get("offset", 0)) >= size:
                continue
            if idle_min > 0 and (now_ts - t.stat().st_mtime) < idle_min * 60:
                continue
        meta = codex_session_meta(t)
        slug_ = codex_store_for(meta, cfg) if codex_session_wanted(meta, sources) else None
        if not slug_:
            # Not a conversation we harvest (exec/subagent run, or a directory no
            # store claims). Mark it read so it is never re-opened; a later turn
            # appended to it is still picked up, and skipped the same way.
            if use_watermark and not dry_run:
                state["files"][fkey] = {"offset": size, "skipped": True}
                save_state(state)
            continue
        if max_files > 0 and processed >= max_files:
            break
        staging = projects / slug_ / "memory" / ".staging"
        if not dry_run:
            staging.mkdir(parents=True, exist_ok=True)
        # Drain the rollout like the Claude path: one window of max_chars after another
        # until its watermark reaches the end, saving state after every window so a
        # killed run loses one window, not every watermark. A dry run previews one window.
        counted = False
        while True:
            before = int(state["files"].get(fkey, {}).get("offset", 0))
            try:
                res = harvest_transcript(
                    t, role, max_chars, state, use_watermark, dry_run,
                    segment=segment_codex_events, staging=staging, fkey=fkey,
                    session_id=meta.get("session_id") or meta.get("id"), client="codex")
            except Exception as e:
                print(f"[harvest] {t.name}: ERROR {e}", file=sys.stderr)
                break
            res["store"] = slug_
            summary.append(res)
            if res.get("segments") and not counted:
                processed += 1; counted = True
            if res.get("candidates") and not dry_run:
                state["codex_stores"] = sorted(set(codex_stores(state)) | {slug_})
            if use_watermark and not dry_run:
                save_state(state)
            after = int(state["files"].get(fkey, {}).get("offset", 0))
            if (not use_watermark or dry_run or res.get("error") or res.get("skipped")
                    or after <= before or after >= t.stat().st_size):
                break
    return summary, state, use_watermark


def main():
    args = sys.argv[1:]
    if "--codex-stores" in args:
        # For memory_pipeline.sh: one store per line, the ones Codex harvest has
        # staged into, so stage ② graduates them too. No LLM, no config gate.
        print("\n".join(codex_stores(load_state())))
        return
    cfg = memory_ai.load()
    if not memory_ai.local_enabled(cfg):
        print("local_enabled is false — harvest skipped.")
        return

    role = "harvest"
    if "--role" in args:
        role = args[args.index("--role") + 1]
    # Fall back to the distill expert if the harvest role isn't configured yet.
    if not memory_ai.expert_model(role, cfg):
        print(f"[harvest] expert '{role}' not configured — falling back to 'distill'", file=sys.stderr)
        role = "distill"
    max_chars = 24000
    if "--max-chars" in args:
        max_chars = int(args[args.index("--max-chars") + 1])
    # Transcripts per run that have new content; 0 (the default since 1.9.0) = all of them. A
    # cap of 4, one window each, with a daily timer, left 430 transcripts (8.7 M chars) behind
    # (2026-11-26): every night now reads everything new. Set it only on a host that cannot
    # spend the model time.
    max_files = int((cfg.get("harvest") or {}).get("max_files_per_run", 0))
    if "--max-files" in args:
        max_files = int(args[args.index("--max-files") + 1])
    dry_run = "--dry-run" in args
    use_watermark = "--since-all" not in args and "--transcript" not in args
    idle_min = float((cfg.get("harvest") or {}).get("idle_minutes", 30))
    if "--idle-minutes" in args:
        idle_min = float(args[args.index("--idle-minutes") + 1])

    source = args[args.index("--source") + 1] if "--source" in args else "claude"
    if source == "codex":
        if "--transcript" not in args and not codex_settings(cfg).get("enabled"):
            print("harvest.codex.enabled is false — codex harvest skipped.")
            return
        only = Path(args[args.index("--transcript") + 1]) if "--transcript" in args else None
        summary, state, use_watermark = harvest_codex(
            cfg, role, max_chars, max_files, idle_min, dry_run, "--since-all" in args, only)
        if use_watermark and not dry_run:
            save_state(state)
        report(summary, role, dry_run, "per-store .staging/ (see store= above)")
        return
    if source != "claude":
        print(f"[harvest] unknown --source {source!r} (claude|codex)", file=sys.stderr)
        sys.exit(2)

    STAGING.mkdir(parents=True, exist_ok=True)

    if "--transcript" in args:
        targets = [Path(args[args.index("--transcript") + 1])]
        use_watermark = False
    else:
        # opencode / Hermes sessions become Claude-shaped transcripts first (see engram_sources.py).
        try:
            import engram_sources
            engram_sources.export(dry_run=dry_run)
        except Exception as e:  # never let a foreign agent's database block the Claude harvest
            print(f"[harvest] agent sources skipped: {e}", file=sys.stderr)
        targets = sorted([*PROJ_DIR.glob("*.jsonl"), *(PROJ_DIR / ".sources").glob("*.jsonl")],
                         key=lambda p: p.stat().st_mtime)

    # Idle-grace: only harvest a FINISHED chat. A transcript still being written
    # (active session) keeps gaining bytes, so harvesting it on a schedule would pay
    # tokens on the growing tail of an in-progress conversation, repeatedly. Skip any
    # transcript touched within `idle_minutes` — harvest it once it has settled.
    now_ts = datetime.datetime.now().timestamp()

    state = load_state()
    summary = []
    processed = 0
    for t in targets:
        if not t.exists():
            print(f"[harvest] not found: {t}", file=sys.stderr)
            continue
        # Cheap skip for fully-harvested transcripts (don't count against the cap).
        if use_watermark:
            if idle_min > 0 and (now_ts - t.stat().st_mtime) < idle_min * 60:
                continue                      # still active — wait until the chat finishes
            off = int(state["files"].get(t.name, {}).get("offset", 0))
            if off >= t.stat().st_size:
                continue
        if max_files > 0 and processed >= max_files:
            break
        # Drain the transcript: one model call per window of max_chars, until its watermark
        # reaches the end. Progress is saved after every window, so a run killed hours in
        # loses one window, not the night. A dry run previews one window (it moves nothing).
        counted = False
        while True:
            before = int(state["files"].get(t.name, {}).get("offset", 0))
            try:
                res = harvest_transcript(t, role, max_chars, state, use_watermark, dry_run)
            except Exception as e:
                print(f"[harvest] {t.name}: ERROR {e}", file=sys.stderr)
                break
            summary.append(res)
            if res.get("segments") and not counted:
                processed += 1; counted = True
            if use_watermark and not dry_run:
                save_state(state)
            after = int(state["files"].get(t.name, {}).get("offset", 0))
            if (not use_watermark or dry_run or res.get("error") or res.get("skipped")
                    or after <= before or after >= t.stat().st_size):
                break

    if use_watermark and not dry_run:
        save_state(state)
    report(summary, role, dry_run, STAGING)


def report(summary, role, dry_run, staged_into):
    # Print a structural summary ONLY — never candidate bodies (may hold secrets).
    total = sum(len(r.get("candidates", [])) for r in summary)
    by_prov = {}
    for r in summary:
        for c in r.get("candidates", []):
            by_prov[c["provenance"]] = by_prov.get(c["provenance"], 0) + 1
    print(f"# memory_harvest — role={role} dry_run={dry_run}")
    print(f"transcripts processed: {sum(1 for r in summary if r.get('segments'))}")
    print(f"candidates staged: {total}   by provenance: {by_prov or '{}'}")
    print(f"  (user-direct = skill-eligible; assistant/unverified = memory-only)")
    for r in summary:
        cs = r.get("candidates", [])
        if not cs:
            continue
        store = f", store={r['store']}" if r.get("store") else ""
        print(f"\n{r['file']}  (segs={r.get('segments')}, user-direct={r.get('user_direct_segs')}{store}):")
        for c in cs:
            nm = _safe_name(c.get("name"))
            print(f"  - [{c['provenance']:<11}] {c.get('type') or '?':<9} {nm}  cites={c['cites']} conf={c.get('confidence')}")
    if not dry_run:
        print(f"\nstaged into {staged_into}  (quarantined — not in recall until graduated)")


if __name__ == "__main__":
    main()
