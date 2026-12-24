#!/usr/bin/env bash
# codex-availability-warn.sh — SessionStart hook.
# Makes an unavailable code-advisor VISIBLE on the TUI (the file name is historical: the
# Codex CLI is no longer the engine, and settings.json/install.sh point at this path):
#  1. If last night's unattended memory apply ran while the code-advisor was unavailable,
#     warn once and clear the marker.
#  2. If the code-advisor is unavailable right now (`--status` exits non-zero), warn that
#     reviews cannot run.
# Read-only, fast, fail-quiet. Plain stdout is surfaced at session start.
set -uo pipefail
export PATH="$HOME/.local/bin:$PATH"

# Never run from a headless/subagent session (e.g. the nightly planner's own claude -p):
# it must not CONSUME the morning markers before the human's interactive session sees them.
[[ -n "${MEMORY_SUBAGENT:-}" ]] && exit 0

# Honour an alternate install home (ENGRAM_BIN/ENGRAM_CLAUDE_HOME), else this
# script's own dir, else the default ~/.claude.
CLAUDE_HOME="${ENGRAM_BIN:-${ENGRAM_CLAUDE_HOME:-$(cd "$(dirname "$0")" && pwd)}}"
[[ -f "$CLAUDE_HOME/memory_ai.py" ]] || CLAUDE_HOME="$HOME/.claude"
ADVISOR="$CLAUDE_HOME/skills/code-advisor/scripts/code_advisor.py"
NIGHTLY_DIR="$CLAUDE_HOME/logs/fixation/nightly"
MARK="$NIGHTLY_DIR/.codex-was-down"
DEFER="$NIGHTLY_DIR/.deferred-for-human"

# 1. Nightly marker (one-shot) — the code-advisor was unavailable; the marker says what the run did.
if [[ -f "$MARK" ]]; then
  WHEN="$(cat "$MARK" 2>/dev/null)"
  echo "⚠️  Last night's memory maintenance had no code-advisor review${WHEN:+: $WHEN}. Details: ~/.claude/logs/fixation/nightly/latest/REPORT.md"
  rm -f "$MARK" 2>/dev/null
fi

# 2. Deferred-for-human marker (one-shot) — the code-advisor WORKED and flagged items the
# nightly agent did NOT apply; they await your manual decision this morning.
if [[ -f "$DEFER" ]]; then
  SUMMARY="$(cat "$DEFER" 2>/dev/null)"
  echo "🟡 Last night's memory maintenance DEFERRED ${SUMMARY:-some decisions} for your manual review (code-advisor/agent would not auto-apply). Act via /memory-curate — details: ~/.claude/logs/fixation/nightly/latest/REPORT.md"
  rm -f "$DEFER" 2>/dev/null
fi

# 3. Current code-advisor availability. Judge by EXIT CODE, never by the status text.
if ! timeout 20 python3 "$ADVISOR" --status >/dev/null 2>&1; then
  echo "⚠️  code-advisor UNAVAILABLE — reviews cannot run (the nightly memory maintenance stays plan-only). Check: python3 $ADVISOR --status"
fi
exit 0
