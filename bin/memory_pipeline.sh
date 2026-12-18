#!/usr/bin/env bash
# memory_pipeline.sh — the unattended memory pipeline (stages ①→⑤), all local.
#
#   ①  memory_harvest.py        transcripts  -> .staging/ (quarantined candidates)
#                               (+ --source codex: Codex CLI sessions, per-store)
#   ②  memory_stage_apply.py    .staging/    -> recall (clean, user-direct only)
#   ⑤  memory_skill_autoinstall.py  fixated memories -> installed skills
#
# Every stage is gated by memory_ai.yaml. `--apply` is passed to stages ②/⑤ but
# graduation/quarantine (②) and skill install (⑤) NO-OP unless their own `enabled:`
# switch is true — so while the lights-out switches are off this run harvests +
# dry-runs the rest (safe to schedule immediately). The exception is TTL expiry in
# stage ②: stale candidates move into .staging/.expired/ on --apply alone
# (housekeeping, no `enabled:` needed; --dry never expires). Gated overall by local_enabled. Appends to the fixation
# log so the SessionStart nudge can surface it.
#
# Usage:
#   memory_pipeline.sh                 # full run (harvest + apply-or-dryrun + autoinstall)
#   memory_pipeline.sh --harvest-only  # stage ① only
#   memory_pipeline.sh --dry           # never pass --apply to any stage

set -uo pipefail
source "${HOME}/.claude/memory_lib.sh" 2>/dev/null || true
AI="${HOME}/.claude/memory_ai.py"
LOGROOT="${HOME}/.claude/logs/fixation"
PIPELOG="${HOME}/.claude/logs/pipeline.log"
mkdir -p "$LOGROOT" "$(dirname "$PIPELOG")"

log() { echo "[$(date -Iseconds)] $*" >> "$PIPELOG"; }

# Master local switch.
if [[ "$(python3 "$AI" --get local_enabled 2>/dev/null)" != "true" ]]; then
    log "local_enabled=false — pipeline skipped"; exit 0
fi

HARVEST_ONLY=0; APPLY="--apply"
for a in "$@"; do
    case "$a" in
        --harvest-only) HARVEST_ONLY=1 ;;
        --dry)          APPLY="" ;;
    esac
done

log "pipeline start (apply='${APPLY:-dry}')"

# ① Harvest new transcript turns into .staging/ (local qwen3-coder:30b).
log "stage ① harvest"
python3 "${HOME}/.claude/memory_harvest.py" >>"$PIPELOG" 2>&1 \
    || log "stage ① harvest errored (see pipeline.log)"
# ①b Codex CLI sessions (a no-op unless harvest.codex.enabled). Each session is
# staged into the store its working directory belongs to, not this one.
python3 "${HOME}/.claude/memory_harvest.py" --source codex >>"$PIPELOG" 2>&1 \
    || log "stage ①b codex harvest errored (see pipeline.log)"

if (( HARVEST_ONLY )); then
    log "harvest-only — done"; exit 0
fi

# ②/④ Graduate clean staged candidates (or dry-run if auto_graduate.enabled=false).
log "stage ②/④ graduate"
python3 "${HOME}/.claude/memory_stage_apply.py" $APPLY >>"$PIPELOG" 2>&1 \
    || log "stage ②/④ graduate errored"
# ...and every other store Codex harvest has staged into: stage-apply reads one
# store, chosen by CLAUDE_MEMORY_SLUG (and ENGRAM_FORCE_SLUG, so the save_memory.sh it runs
# writes into this store rather than the one an engram.env pin names). On a pinned install
# harvest stages Codex sessions only into the pin, which the plain run above covers only if
# the pin was EXPORTED: a bare `CLAUDE_MEMORY_SLUG=-pin` in engram.env is an unexported shell
# variable here, so the stage-apply child never sees it and graduates the $HOME-derived store.
# PLAIN_SLUG is therefore the store that child actually used (the exported value), not
# memory_slug(); any Codex store other than it gets its own forced run.
PLAIN_SLUG="$(bash -c 'printf %s "${CLAUDE_MEMORY_SLUG:-}"' 2>/dev/null)"
PLAIN_SLUG="${PLAIN_SLUG:-$(printf '%s' "$HOME" | sed 's|/|-|g')}"
while IFS= read -r codex_store; do
    [[ -z "$codex_store" || "$codex_store" == "$PLAIN_SLUG" ]] && continue
    log "stage ②/④ graduate ($codex_store, from codex)"
    ENGRAM_FORCE_SLUG="$codex_store" CLAUDE_MEMORY_SLUG="$codex_store" python3 "${HOME}/.claude/memory_stage_apply.py" $APPLY \
        >>"$PIPELOG" 2>&1 || log "stage ②/④ graduate errored ($codex_store)"
done < <(python3 "${HOME}/.claude/memory_harvest.py" --codex-stores 2>/dev/null)

# ⑤ Guarded skill auto-install (or dry-run if skill_autoinstall.enabled=false).
log "stage ⑤ skill auto-install"
python3 "${HOME}/.claude/memory_skill_autoinstall.py" $APPLY >>"$PIPELOG" 2>&1 \
    || log "stage ⑤ skill auto-install errored"

log "pipeline done"
