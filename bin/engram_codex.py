#!/usr/bin/env python3
"""engram_codex.py — make OpenAI's Codex CLI an engram memory client.

Claude Code is wired to engram by install.sh (MCP servers, the prompt hook, the
memory store it writes into). This does the same for Codex, against its own
config under $CODEX_HOME (default ~/.codex):

  * MCP     — `engram-rust` (memory_recall; wiki_search / wiki_fetch / wiki_write
              only where the wiki add-on is on and a tenant has a vault),
              registered with `codex mcp add`.
              Launched with --nearest-store: Codex starts MCP servers in the
              SESSION's directory, and a Codex session in a project subdirectory
              belongs to the project's store, not to a store named after the
              subdirectory.
              Registered with default_tools_approval_mode = "writes": Codex
              otherwise asks before EVERY MCP call (and refuses them outright in
              `codex exec`), while engram-mcp annotates recall as readOnlyHint,
              so recall never prompts.
  * Hook    — UserPromptSubmit -> engram-recall-hook --nearest-store
              --interactive-only, merged into hooks.json. Plain stdout from that
              hook becomes developer context in Codex exactly as in Claude Code.
              --interactive-only keeps recall out of `codex exec` runs (review
              gates, advisors, other agents), which fire the same hook.
  * Trust   — Codex silently SKIPS a hook nobody has trusted, and trust is
              pinned to the hook's hash. The hash is Codex's own, so it is read
              back from `codex app-server` (hooks/list) and persisted through it
              (config/batchWrite) rather than recomputed here. Every install
              re-checks, because any edit to hooks.json invalidates it.
  * AGENTS  — a marker-delimited block in $CODEX_HOME/AGENTS.md telling Codex
              how the memory works and how to save to it. It names wiki_search /
              wiki_fetch in one static clause ("where the server also lists"),
              so the block reads no config and `status` cannot drift when a
              vault is added or removed.

Harvest (encoding Codex sessions into memories) is not configured here; it is
`harvest.codex.enabled` in engram.yaml, read by memory_harvest.py --source codex.

CLI:
  engram_codex.py install   [--engram-home DIR] [--codex-home DIR] [--no-trust]
  engram_codex.py uninstall [--engram-home DIR] [--codex-home DIR]
  engram_codex.py status    [--engram-home DIR] [--codex-home DIR]
Exit status: 0 ok, 1 something is not wired (status) or failed (install),
3 codex is not installed.
"""
from __future__ import annotations

import argparse
import json
import os
import queue
import re
import shlex
import shutil
import subprocess
import sys
import threading
from pathlib import Path

MCP_NAME = "engram-rust"
APPROVAL_KEY = f"mcp_servers.{MCP_NAME}.default_tools_approval_mode"
APPROVAL_MODE = "writes"  # prompt only for tools not annotated readOnlyHint
BEGIN = "<!-- engram:begin — managed by engram (install.sh --codex); edits inside are replaced -->"
END = "<!-- engram:end -->"
# Every command an earlier or current engram registered as the Codex prompt
# hook, so a reinstall replaces it instead of stacking a second recall.
HOOK_MARKERS = ("engram-recall-hook", "memory-recall-inject.py")
HOOK_TIMEOUT_S = 10   # the hook enforces its own, much shorter, recall budget


class Paths:
    def __init__(self, engram_home=None, codex_home=None):
        self.engram = Path(engram_home or os.environ.get("ENGRAM_BIN")
                           or Path.home() / ".claude").expanduser()
        self.codex = Path(codex_home or os.environ.get("CODEX_HOME")
                          or Path.home() / ".codex").expanduser()
        self.config = self.engram / "engram.yaml"
        self.mcp_bin = self.engram / "rust" / "engram-mcp"
        self.hook_bin = self.engram / "rust" / "engram-recall-hook"
        self.hooks_json = self.codex / "hooks.json"
        self.agents_md = self.codex / "AGENTS.md"

    def env(self) -> dict:
        """Environment for anything Codex launches: it is not the daemon's."""
        return {**os.environ, "CODEX_HOME": str(self.codex)}


def codex_bin():
    return os.environ.get("ENGRAM_CODEX_BIN") or shutil.which("codex")


def say(msg):
    print(f"  {msg}")


# ── MCP ──────────────────────────────────────────────────────────────────────

def desired_mcp(p: Paths) -> dict:
    return {"command": str(p.mcp_bin), "args": ["--nearest-store"],
            "env": {"ENGRAM_BIN": str(p.engram), "ENGRAM_CONFIG": str(p.config)}}


def current_mcp(p: Paths, codex):
    out = subprocess.run([codex, "mcp", "get", MCP_NAME, "--json"], env=p.env(),
                         capture_output=True, text=True)
    if out.returncode != 0:
        return None
    try:
        transport = json.loads(out.stdout).get("transport") or {}
    except ValueError:
        return None
    return {"command": transport.get("command"), "args": transport.get("args") or [],
            "env": transport.get("env") or {}}


def install_mcp(p: Paths, codex) -> bool:
    want = desired_mcp(p)
    if current_mcp(p, codex) == want:
        say(f"MCP {MCP_NAME}: already registered")
        return True
    cmd = [codex, "mcp", "add", MCP_NAME]
    for key, value in want["env"].items():
        cmd += ["--env", f"{key}={value}"]
    cmd += ["--", want["command"], *want["args"]]
    if subprocess.run(cmd, env=p.env(), capture_output=True, text=True).returncode != 0:
        say(f"MCP {MCP_NAME}: `codex mcp add` failed")
        return False
    say(f"MCP {MCP_NAME}: registered ({want['command']} --nearest-store)")
    return True


def uninstall_mcp(p: Paths, codex):
    current = current_mcp(p, codex)
    # Only remove a registration that is ours: same name, engram's binary.
    if current and "engram-mcp" in (current.get("command") or ""):
        subprocess.run([codex, "mcp", "remove", MCP_NAME], env=p.env(), capture_output=True)
        say(f"MCP {MCP_NAME}: removed")


# ── hooks.json ───────────────────────────────────────────────────────────────

def hook_command(p: Paths) -> str:
    return (f"{shlex.quote(str(p.hook_bin))} --config {shlex.quote(str(p.config))} "
            "--nearest-store --interactive-only")


def _is_engram_hook(handler) -> bool:
    command = (handler or {}).get("command") or ""
    return any(marker in command for marker in HOOK_MARKERS)


def load_hooks(p: Paths) -> dict:
    try:
        data = json.loads(p.hooks_json.read_text())
    except FileNotFoundError:
        return {}
    except ValueError as error:
        raise SystemExit(f"{p.hooks_json} is not valid JSON ({error}); not touching it")
    return data if isinstance(data, dict) else {}


def write_hooks(p: Paths, data: dict):
    p.hooks_json.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.hooks_json.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(data, indent=2) + "\n")
    tmp.replace(p.hooks_json)


def strip_engram_hooks(data: dict) -> dict:
    """`data` without any engram prompt hook; groups left empty are dropped."""
    groups = ((data.get("hooks") or {}).get("UserPromptSubmit")) or []
    kept = []
    for group in groups:
        handlers = [h for h in (group.get("hooks") or []) if not _is_engram_hook(h)]
        if handlers:
            kept.append({**group, "hooks": handlers})
        elif not group.get("hooks"):
            kept.append(group)
    hooks = dict(data.get("hooks") or {})
    if kept:
        hooks["UserPromptSubmit"] = kept
    else:
        hooks.pop("UserPromptSubmit", None)
    out = dict(data)
    if hooks:
        out["hooks"] = hooks
    else:
        out.pop("hooks", None)
    return out


def install_hook(p: Paths) -> bool:
    if not os.access(p.hook_bin, os.X_OK):
        say(f"hook: {p.hook_bin} not built — Codex gets MCP recall but no auto-recall")
        return False
    data = load_hooks(p)
    want = {"type": "command", "command": hook_command(p), "timeout": HOOK_TIMEOUT_S}
    engram = [h for g in ((data.get("hooks") or {}).get("UserPromptSubmit") or [])
              for h in (g.get("hooks") or []) if _is_engram_hook(h)]
    if engram == [want]:
        say("hook: UserPromptSubmit already registered")
        return True
    # Rewriting moves the handler, which changes the key Codex trusts it by;
    # that is why trust is always re-checked after this.
    data = strip_engram_hooks(data)
    data.setdefault("hooks", {}).setdefault("UserPromptSubmit", []).append({"hooks": [want]})
    write_hooks(p, data)
    say(f"hook: UserPromptSubmit -> {p.hook_bin.name} (in {p.hooks_json})")
    return True


def uninstall_hook(p: Paths):
    data = load_hooks(p)
    stripped = strip_engram_hooks(data)
    if stripped != data:
        if stripped:
            write_hooks(p, stripped)
        else:
            p.hooks_json.unlink()
        say("hook: removed")


# ── trust, via Codex's own app-server ────────────────────────────────────────

class AppServer:
    """Minimal JSON-RPC client for `codex app-server` (newline-delimited)."""

    def __init__(self, p: Paths, codex, timeout=30):
        self.timeout = timeout
        self.proc = subprocess.Popen([codex, "app-server"], env=p.env(), cwd=str(p.codex),
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.DEVNULL, text=True)
        self.lines = queue.Queue()
        threading.Thread(target=self._pump, daemon=True).start()
        self.next_id = 0
        self.call("initialize", {"clientInfo": {"name": "engram", "version": "1"}})
        self._send({"jsonrpc": "2.0", "method": "initialized"})

    def _pump(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def _send(self, message):
        self.proc.stdin.write(json.dumps(message) + "\n")
        self.proc.stdin.flush()

    def call(self, method, params):
        self.next_id += 1
        self._send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        while True:
            line = self.lines.get(timeout=self.timeout)
            if line is None:
                raise RuntimeError("codex app-server exited")
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if message.get("id") == self.next_id:
                if "error" in message:
                    raise RuntimeError(f"{method}: {message['error']}")
                return message.get("result") or {}

    def close(self):
        self.proc.kill()
        self.proc.wait()


def engram_hook_entries(server: AppServer, p: Paths) -> list:
    """Codex's view of the engram prompt hook(s) in our hooks.json."""
    listed = server.call("hooks/list", {"cwds": [str(p.codex)]})
    entries = []
    for group in listed.get("data") or []:
        for hook in group.get("hooks") or []:
            if hook.get("sourcePath") == str(p.hooks_json) and _is_engram_hook(hook):
                entries.append(hook)
    return entries


def approval_mode(p: Paths):
    """The configured approval mode for our server, read off config.toml."""
    try:
        text = (p.codex / "config.toml").read_text()
    except OSError:
        return None
    try:
        import tomllib
    except ImportError:  # python < 3.11: read just the one key we write
        section = re.search(
            rf'^\[mcp_servers\.(?:"{MCP_NAME}"|{MCP_NAME})\][ \t]*\n(.*?)(?=^\[|\Z)',
            text, re.MULTILINE | re.DOTALL)
        value = section and re.search(
            r'^default_tools_approval_mode\s*=\s*"([^"]*)"', section.group(1), re.MULTILINE)
        return value.group(1) if value else None
    try:
        config = tomllib.loads(text)
    except ValueError:
        return None
    return ((config.get("mcp_servers") or {}).get(MCP_NAME) or {}).get("default_tools_approval_mode")


def configure(p: Paths, codex, trust: bool) -> bool:
    """Settings `codex mcp add` cannot express, written through Codex itself:
    the MCP approval mode, and (unless `trust` is off) trust for the hook."""
    try:
        server = AppServer(p, codex)
    except (OSError, RuntimeError, queue.Empty) as error:
        say(f"codex app-server unavailable ({error}): set {APPROVAL_KEY} = "
            f'"{APPROVAL_MODE}" in config.toml and trust the engram hook with /hooks')
        return False
    try:
        if approval_mode(p) == APPROVAL_MODE:
            say(f"MCP {MCP_NAME}: approval mode already '{APPROVAL_MODE}'")
        else:
            server.call("config/batchWrite", {"edits": [{
                "keyPath": APPROVAL_KEY, "value": APPROVAL_MODE, "mergeStrategy": "replace"}]})
            say(f"MCP {MCP_NAME}: approval mode '{APPROVAL_MODE}' (read-only tools run unprompted)")
        return trust_hook(server, p) if trust else True
    except (RuntimeError, queue.Empty) as error:
        say(f"codex config write failed ({error})")
        return False
    finally:
        server.close()


def trust_hook(server: AppServer, p: Paths) -> bool:
    try:
        entries = engram_hook_entries(server, p)
        if not entries:
            say("trust: Codex does not list the engram hook — check `codex` /hooks")
            return False
        for hook in entries:
            if hook.get("trustStatus") == "trusted":
                say("trust: hook already trusted")
                continue
            server.call("config/batchWrite", {"edits": [{
                "keyPath": f'hooks.state."{hook["key"]}".trusted_hash',
                "value": hook["currentHash"], "mergeStrategy": "replace"}]})
            say(f"trust: hook trusted ({hook['currentHash'][:19]}…)")
        return all(h.get("trustStatus") == "trusted" for h in engram_hook_entries(server, p))
    except (RuntimeError, queue.Empty, KeyError) as error:
        say(f"trust: failed ({error}) — run /hooks in Codex and trust the engram hook")
        return False


# ── AGENTS.md ────────────────────────────────────────────────────────────────

def agents_block(p: Paths) -> str:
    save = shlex.quote(str(p.engram / "save_memory.sh"))
    projects = p.engram / "projects"
    engram_env = p.engram / "engram.env"
    return f"""{BEGIN}
## Memory (engram)

You share a persistent memory with the operator's other agents (Claude Code),
served by engram. Memories are short markdown facts.

- **Recall is automatic.** Before each prompt, memories relevant to it arrive as a
  `<relevant-memory>` block. They were true when written: verify a file, flag or
  version they name before relying on it.
- **Look things up on demand** with the `{MCP_NAME}` MCP tools: `memory_recall`
  for decisions, preferences, infrastructure and project facts; where the server
  also lists `wiki_search` and `wiki_fetch`, `wiki_search` then `wiki_fetch` for
  runbooks and notes. Check memory before asking the operator something an agent
  may already have been told.
- **Saving is mostly automatic.** After an interactive session goes idle, engram
  harvests durable facts from it for review. When the operator explicitly asks
  you to remember something, save it yourself:
  1. Pick the store. If `{engram_env}` sets `CLAUDE_MEMORY_SLUG`, that pin is the
     store whatever the working directory (use the pinned value as `<slug>`; with
     a pin the saver ignores any other slug). Otherwise it is the deepest
     directory at or above the working directory that has
     `{projects}/<slug>/memory`, where `<slug>` is that directory's path with
     every `/` replaced by `-` (`/srv/app` -> `-srv-app`); when the install
     configures tenants, only a directory whose store a tenant claims counts. If
     there is no pin and none exists, say so rather than creating one.
  2. Pipe the memory into the saver:
     `CLAUDE_MEMORY_SLUG=<slug> {save} <type>_<kebab-name>.md "<one-line description>"`
     with this content on stdin:
     ```
     ---
     name: <kebab-name>
     description: <the same one line>
     metadata:
       type: user | feedback | project | reference
     ---

     <the fact; for feedback/project add **Why:** and **How to apply:** lines>
     ```
- Save durable facts only (decisions, preferences, stable config), never session
  status, and never secrets: passwords, tokens and keys do not go into memory.
{END}"""


def install_agents(p: Paths):
    text = p.agents_md.read_text() if p.agents_md.exists() else ""
    block = agents_block(p)
    if BEGIN in text and END in text:
        head, rest = text.split(BEGIN, 1)
        _, tail = rest.split(END, 1)
        new = head + block + tail
    else:
        new = (text.rstrip("\n") + "\n\n" if text.strip() else "") + block + "\n"
    if new == text:
        say("AGENTS.md: engram block up to date")
        return
    p.agents_md.parent.mkdir(parents=True, exist_ok=True)
    p.agents_md.write_text(new)
    say(f"AGENTS.md: engram block written ({p.agents_md})")


def uninstall_agents(p: Paths):
    if not p.agents_md.exists():
        return
    text = p.agents_md.read_text()
    if BEGIN not in text or END not in text:
        return
    head, rest = text.split(BEGIN, 1)
    _, tail = rest.split(END, 1)
    head, tail = head.rstrip("\n"), tail.lstrip("\n")
    new = head + ("\n" if head else "") + tail
    if new.strip():
        p.agents_md.write_text(new)
    else:
        p.agents_md.unlink()
    say("AGENTS.md: engram block removed")


# ── status ───────────────────────────────────────────────────────────────────

def harvest_enabled(p: Paths) -> bool:
    try:
        import yaml
        cfg = yaml.safe_load(p.config.read_text()) or {}
    except Exception:
        return False
    return bool(((cfg.get("harvest") or {}).get("codex") or {}).get("enabled"))


def status(p: Paths, codex) -> bool:
    checks = []
    checks.append(("MCP " + MCP_NAME, current_mcp(p, codex) == desired_mcp(p)))
    checks.append((f"MCP approval mode '{APPROVAL_MODE}'", approval_mode(p) == APPROVAL_MODE))
    engram = [h for g in ((load_hooks(p).get("hooks") or {}).get("UserPromptSubmit") or [])
              for h in (g.get("hooks") or []) if _is_engram_hook(h)]
    checks.append(("prompt hook", [h.get("command") for h in engram] == [hook_command(p)]))
    trusted = False
    if engram:
        try:
            server = AppServer(p, codex)
            try:
                entries = engram_hook_entries(server, p)
                trusted = bool(entries) and all(h.get("trustStatus") == "trusted" for h in entries)
            finally:
                server.close()
        except (OSError, RuntimeError, queue.Empty):
            pass
    checks.append(("prompt hook trusted", trusted))
    text = p.agents_md.read_text() if p.agents_md.exists() else ""
    checks.append(("AGENTS.md block", BEGIN in text and agents_block(p) in text))
    for label, ok in checks:
        print(f"  {'✅' if ok else '❌'} {label}")
    print(f"  {'✅' if harvest_enabled(p) else '➖'} session harvest "
          f"(harvest.codex.enabled in {p.config})")
    return all(ok for _, ok in checks)


def main(argv=None):
    ap = argparse.ArgumentParser(description="Wire the Codex CLI to engram.")
    ap.add_argument("action", choices=("install", "uninstall", "status"))
    ap.add_argument("--engram-home")
    ap.add_argument("--codex-home")
    ap.add_argument("--no-trust", action="store_true",
                    help="register the hook but leave trusting it to /hooks in Codex")
    args = ap.parse_args(argv)
    p = Paths(args.engram_home, args.codex_home)
    codex = codex_bin()
    if not codex:
        print("codex CLI not found on PATH — nothing to do")
        return 3
    print(f"engram ⇄ codex ({p.codex}):")
    if args.action == "status":
        return 0 if status(p, codex) else 1
    if args.action == "uninstall":
        uninstall_mcp(p, codex)
        uninstall_hook(p)
        uninstall_agents(p)
        return 0
    ok = install_mcp(p, codex)
    hooked = install_hook(p)
    ok = configure(p, codex, trust=hooked and not args.no_trust) and ok
    install_agents(p)
    if not harvest_enabled(p):
        say("harvest: off — set harvest.codex.enabled: true in engram.yaml to learn from Codex sessions")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
