#!/usr/bin/env python3
"""Codex CLI sessions are harvested like Claude Code transcripts — but only the
right ones, from the right text, into the right store.

Regressions covered:
  1. Only interactive, top-level sessions are read. Most rollouts on an engram
     host are `codex exec` runs (engram's own Codex advisor, review gates, other
     agents) and subagent / guardian-review threads; harvesting those encodes
     tool prompts as facts.
  2. Only the operator's and the assistant's words become segments. The
     `response_item` user messages also carry the injected AGENTS.md and
     environment context, and must not be read as user-direct.
  3. Both rollout styles parse: `item_completed` UserMessage/AgentMessage
     (current) and `user_message`/`agent_message` (older Codex).
  4. A session is staged into the store its cwd belongs to — the nearest claimed
     store, never a catch-all ancestor (`/root`, `$HOME`) — and a session under no
     store is skipped, not dumped into the default one.
  5. Watermarks live under `codex/<file>`, skipped rollouts are marked read, the
     touched stores are recorded for stage-apply, and candidates say `client: codex`.
"""
import importlib.util
import json
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.modules.setdefault("memory_ai", types.ModuleType("memory_ai"))


def _load(name, rel):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


# memory_harvest imports engram_tenant lazily, from ~/.claude on a real install;
# pin the repo copy so the test exercises this tree, installed or not.
tenant = _load("engram_tenant", "bin/engram_tenant.py")
mh = _load("mh", "bin/memory_harvest.py")

CFG = {
    "harvest": {"idle_minutes": 0, "codex": {"enabled": True}},
    "tenants": {
        "homelab": {"slugs": ["-root"]},
        "work": {"slugs": ["-root-work", "-root-work-api"]},
    },
}


def _ev(payload, kind="event_msg"):
    return json.dumps({"type": kind, "payload": payload}) + "\n"


def _meta(cwd, source="cli", thread_source="user", sid="s-1"):
    return json.dumps({"type": "session_meta", "payload": {
        "session_id": sid, "cwd": cwd, "originator": "codex-tui",
        "source": source, "thread_source": thread_source}}) + "\n"


def _user_item(text):
    return _ev({"type": "item_completed", "item": {
        "type": "UserMessage", "content": [{"type": "text", "text": text}]}})


def _agent_item(text):
    return _ev({"type": "item_completed", "item": {
        "type": "AgentMessage", "content": [{"type": "Text", "text": text}]}})


def _injected_context():
    return _ev({"type": "message", "role": "user", "content": [
        {"type": "input_text", "text": "# AGENTS.md instructions\n<INSTRUCTIONS>x</INSTRUCTIONS>"}]},
        kind="response_item")


def test_segmentation_reads_only_dialogue():
    lines = [
        _injected_context(),
        _user_item("the api deploys from the release branch only"),
        _ev({"type": "item_completed", "item": {"type": "CommandExecution", "command": ["ls"]}}),
        _ev({"type": "item_completed", "item": {"type": "Reasoning", "summary_text": ["x"]}}),
        _agent_item("Understood: release branch only."),
        _user_item("<relevant-memory>\n- injected: recall\n</relevant-memory>"),
    ]
    segs = mh.segment_codex_events(lines)
    assert [(s["id"], s["kind"]) for s in segs] == [("U1", "user-direct"), ("A1", "assistant")], segs
    assert "AGENTS.md" not in json.dumps(segs), "injected AGENTS.md context leaked into segments"
    # legacy style
    legacy = mh.segment_codex_events([
        _ev({"type": "user_message", "message": "remember the nas is 10.0.0.5"}),
        _ev({"type": "agent_message", "message": "Noted."})])
    assert [s["kind"] for s in legacy] == ["user-direct", "assistant"], legacy
    print("ok — codex segmentation: dialogue only, both rollout styles")


def test_session_filter():
    wanted = mh.codex_session_wanted
    sources = mh.CODEX_DEFAULT_SOURCES
    meta = lambda **kw: json.loads(_meta("/root", **kw))["payload"]
    assert wanted(meta(), sources)
    assert wanted(meta(source="vscode"), sources)
    assert not wanted(meta(source="exec"), sources), "codex exec must not be harvested"
    assert not wanted(meta(source={"subagent": {"other": "guardian"}},
                           thread_source="guardian_review"), sources)
    assert not wanted(meta(thread_source="subagent"), sources)
    assert not wanted(None, sources)
    print("ok — codex session filter: interactive top-level only")


def test_nearest_store_slug():
    nearest = lambda d: tenant.nearest_store_slug(d, CFG)
    os.environ["HOME"] = "/root"
    assert nearest("/root") == "-root"
    assert nearest("/root/work/api/src") == "-root-work-api", "deepest claimed store wins"
    assert nearest("/root/work/web") == "-root-work"
    assert nearest("/root/scratch") is None, "/root is a catch-all: exact match only"
    assert nearest("/srv/x") is None
    with tempfile.TemporaryDirectory() as d:
        (Path(d) / "-srv-app" / "memory").mkdir(parents=True)
        legacy = {}
        assert tenant.nearest_store_slug("/srv/app/src", legacy, store_root=d) == "-srv-app"
        assert tenant.nearest_store_slug("/srv/other", legacy, store_root=d) is None
    print("ok — nearest store: claimed stores, deepest first, no catch-all adoption")


def test_harvest_routes_sessions_to_their_stores():
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        codex = d / "codex"
        day = codex / "sessions" / "2026" / "10" / "12"
        day.mkdir(parents=True)
        engram = d / "engram"
        os.environ["ENGRAM_BIN"] = str(engram)
        os.environ["HOME"] = "/root"
        mh.STATE_PATH = d / "state.json"
        cfg = json.loads(json.dumps(CFG))
        cfg["harvest"]["codex"]["home"] = str(codex)

        def rollout(name, *lines):
            (day / f"rollout-{name}.jsonl").write_text("".join(lines))

        rollout("api", _meta("/root/work/api/src", sid="sid-api"),
                _user_item("the api must always deploy from the release branch"),
                _agent_item("ok"))
        rollout("exec", _meta("/root/work/api", source="exec", sid="sid-exec"),
                _user_item("Review this diff. VERDICT: APPROVE or REJECT"))
        rollout("scratch", _meta("/root/scratch", sid="sid-scratch"),
                _user_item("this lives under no claimed store at all"))

        prompts = []

        def generate(prompt, role=None):
            prompts.append(prompt)
            return json.dumps([{"name": "api-deploys-from-release", "type": "project",
                                "description": "API deploys from release branch",
                                "body": "Deploys of the API go from the release branch.",
                                "cites": ["U1"], "confidence": 0.9}])

        mh.memory_ai.ollama_generate = generate
        mh.memory_ai.is_transient_fact = lambda name, desc: False
        summary, state, use_watermark = mh.harvest_codex(
            cfg, "harvest", 24000, 4, 0, False, False)
        assert use_watermark
        assert len(prompts) == 1, f"only the interactive, claimed session is read ({len(prompts)} LLM calls)"
        assert "VERDICT" not in prompts[0] and "no claimed store" not in prompts[0]
        staged = list((engram / "projects" / "-root-work-api" / "memory" / ".staging").glob("*.md"))
        assert len(staged) == 1, staged
        text = staged[0].read_text()
        assert "client: codex" in text and "source_session: sid-api" in text, text
        assert not (engram / "projects" / "-root" / "memory" / ".staging").exists(), \
            "nothing may fall through to the catch-all store"
        files = state["files"]
        assert set(files) == {"codex/rollout-api.jsonl", "codex/rollout-exec.jsonl",
                              "codex/rollout-scratch.jsonl"}, files
        assert files["codex/rollout-exec.jsonl"].get("skipped")
        assert files["codex/rollout-scratch.jsonl"].get("skipped")
        assert mh.codex_stores(state) == ["-root-work-api"]
        assert summary[0]["store"] == "-root-work-api"

        # a second pass reads nothing: every rollout is at its watermark
        mh.save_state(state)   # as main() does after harvest_codex returns
        prompts.clear()
        mh.harvest_codex(cfg, "harvest", 24000, 4, 0, False, False)
        assert not prompts, "watermarked rollouts must not be re-read"
    print("ok — codex harvest: per-store staging, exec/unclaimed skipped, watermarked")


if __name__ == "__main__":
    test_segmentation_reads_only_dialogue()
    test_session_filter()
    test_nearest_store_slug()
    test_harvest_routes_sessions_to_their_stores()
