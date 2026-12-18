#!/usr/bin/env bash
# update.sh — bring an existing engram install up to date. Dry-run by default.
#
#   ./update.sh                  # show what would change; touches nothing
#   ./update.sh --apply          # pull, reinstall, restore overrides, rebuild, verify
#   ./update.sh --apply --daemon none -- --no-graph   # args after -- go to install.sh
#   ./update.sh --branch release/2.0 --apply          # deploy a branch other than the default
#   ./update.sh --stash --apply  # stash local edits (kept, never re-applied) instead of refusing
#
# install.sh already is the idempotent installer/updater (it preserves engram.yaml).
# This wraps the steps it does not cover, each of which bit a real update:
#   1. pull safely: fast-forward only, clean tree (or --stash), the default branch (or
#      the one --branch names, which must be the one checked out);
#   2. re-run install.sh with the daemon mode the box ALREADY uses (detected), so a
#      manual-only box (engram.timer off) is not switched back to a scheduled one; a box
#      running the system-wide engram-daemon.service counts as systemd (install.sh then
#      leaves the per-user timer and API off);
#   3. restore local overrides: every file under ~/.claude/engram-local-overrides/
#      is copied back over ~/.claude after the install, which otherwise overwrites
#      hand-customised files (e.g. commands/*.md) with the repo's copies;
#   4. rebuild + restart the Atlas web UI and restart the Rust API when they are
#      installed (install.sh knows neither), each in the systemd scope its unit lives in
#      (system or --user, detected per unit);
#   5. verify at the user layer: the registered recall hook still injects memories,
#      the Atlas still answers. Exit 1 if not, with the rollback command.
#
# Preflight (both modes): every engram unit's ExecStart program must exist, and a Python
# one must be 3.10 or newer (the engine needs it; a unit still on an older interpreter is
# reported with the fix). --apply refuses to start while a unit fails it. When
# ENGRAM_PYTHON is unset, install.sh is given the interpreter the daemon unit already
# runs, so a reinstall does not swap it for whatever python3 is first on PATH.
#
# Environment for tests only: ENGRAM_INSTALL_CMD (the installer), ENGRAM_SYSTEMCTL (the
# systemctl to call).
set -euo pipefail

REPO="$(cd "$(dirname "$0")" && pwd)"
CLAUDE="${ENGRAM_CLAUDE_HOME:-$HOME/.claude}"
INSTALL="${ENGRAM_INSTALL_CMD:-$REPO/install.sh}"   # overridable for tests only
SYSTEMCTL="${ENGRAM_SYSTEMCTL:-systemctl}"          # overridable for tests only
OVERRIDES="$CLAUDE/engram-local-overrides"
APPLY=0; DAEMON=""; BRANCH_WANTED=""; STASH=0; INSTALL_ARGS=()
while [[ $# -gt 0 ]]; do case "$1" in
  --apply) APPLY=1; shift;;
  --daemon) DAEMON="$2"; shift 2;;
  --branch) BRANCH_WANTED="$2"; shift 2;;
  --stash) STASH=1; shift;;
  --) shift; INSTALL_ARGS=("$@"); break;;
  -h|--help) sed -n '2,32p' "$0"; exit 0;;
  *) echo "unknown argument: $1 (see --help)" >&2; exit 2;;
esac; done

say()  { printf '\033[1;36m[update]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[update] warning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31m[update] error:\033[0m %s\n' "$*" >&2; exit 1; }

# sctl <user|system> <args...> — systemctl in one scope.
sctl() { local scope="$1"; shift; if [[ "$scope" == user ]]; then "$SYSTEMCTL" --user "$@"; else "$SYSTEMCTL" "$@"; fi; }
# unit_scope <unit> — where a unit is defined: user (wins, as before), system, or nothing.
unit_scope() {
  if sctl user cat "$1" >/dev/null 2>&1; then echo user
  elif sctl system cat "$1" >/dev/null 2>&1; then echo system
  fi
}
# engram_units — "<scope> <unit>" for engram.service and every engram-*.service, in both
# scopes.
engram_units() {
  local scope unit
  for scope in user system; do
    sctl "$scope" list-unit-files --no-legend --plain 'engram.service' 'engram-*.service' 2>/dev/null \
      | awk '{print $1}' | while read -r unit; do
        [[ "$unit" == engram.service || "$unit" == engram-*.service ]] && echo "$scope $unit"
      done
  done
  return 0
}
# exec_start <scope> <unit> — the first ExecStart= command line, prefixes stripped.
exec_start() {
  sctl "$1" cat "$2" 2>/dev/null | sed -n 's/^ExecStart=//p' | grep -v '^$' | head -n1 \
    | sed -E 's/^[-@:+!]+//'
}
# python_ok <interpreter> — 0 when it runs and is 3.10+.
python_ok() {
  "$1" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 10) else 1)' 2>/dev/null
}

cd "$REPO"
# ── 1. safe pull ──────────────────────────────────────────────────────────────
DEFAULT="$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null | sed 's|^origin/||')"
DEFAULT="${DEFAULT:-main}"
TARGET="${BRANCH_WANTED:-$DEFAULT}"
BRANCH="$(git rev-parse --abbrev-ref HEAD)"
if [[ "$BRANCH" != "$TARGET" ]]; then
  if [[ -n "$BRANCH_WANTED" ]]; then
    die "on '$BRANCH', not '$TARGET': switch first (git switch $TARGET), then re-run with --branch $TARGET"
  fi
  die "on '$BRANCH', not '$DEFAULT': updates deploy the default branch only (git switch $DEFAULT, or --branch $BRANCH)"
fi
STASHED=""
if ! { git diff --quiet && git diff --cached --quiet; }; then
  ((STASH)) || die "uncommitted changes in $REPO; commit or stash them first, or pass --stash (an update must not mix them in)"
  if ((APPLY)); then
    tag="engram-update-$(date -u +%Y%m%dT%H%M%SZ)-$$"
    git stash push -q -m "$tag"
    STASHED="$(git stash list --format='%H %gs' | awk -v t="$tag" 'index($0, t) {print $1; exit}')"
    [[ -n "$STASHED" ]] || die "git stash did not record the changes; nothing was updated"
    say "local changes stashed as $tag (${STASHED:0:12}); they are NOT re-applied"
  else
    say "local changes would be stashed (--stash) and left stashed"
  fi
fi
git fetch -q origin "$TARGET"
OLD="$(git rev-parse HEAD)"
NEW="$(git rev-parse "origin/$TARGET")"
git merge-base --is-ancestor "$OLD" "$NEW" \
  || die "local $TARGET has commits that origin/$TARGET lacks; refusing to update a diverged tree"

if [[ "$OLD" == "$NEW" ]]; then
  say "already at origin/$TARGET (${OLD:0:7}); reinstall + verify only"
else
  say "$(git rev-list --count "$OLD..$NEW") new commit(s) on origin/$TARGET:"
  git log --oneline --no-decorate "$OLD..$NEW" | sed 's/^/    /'
fi

# ── 2. daemon mode the box already uses ────────────────────────────────────────
if [[ -z "$DAEMON" ]]; then
  if sctl user is-enabled engram.timer >/dev/null 2>&1 \
      || sctl system is-enabled engram-daemon.service >/dev/null 2>&1; then
    DAEMON=systemd
  else
    DAEMON=none
  fi
fi

# ── preflight: what every engram unit runs ─────────────────────────────────────
UNITS=()
mapfile -t UNITS < <(engram_units)
PREFLIGHT_FAIL=0
ATLAS_UNITS=()
DAEMON_PY=""
for entry in "${UNITS[@]}"; do
  scope="${entry%% *}"; unit="${entry#* }"
  cmd="$(exec_start "$scope" "$unit")"
  [[ -n "$cmd" ]] || continue
  prog="${cmd%% *}"
  [[ "$cmd" == *atlas_api.py* ]] && ATLAS_UNITS+=("$scope $unit")
  if [[ ! -x "$prog" ]]; then
    warn "$unit ($scope) runs $prog, which is missing or not executable"
    PREFLIGHT_FAIL=1; continue
  fi
  case "$(basename "$prog")" in
    python|python3|python3.*)
      if python_ok "$prog"; then
        [[ "$cmd" == *engram-daemon.py* && -z "$DAEMON_PY" ]] && DAEMON_PY="$prog"
        if [[ "$cmd" == *atlas_api.py* ]] && ! "$prog" -c 'import fastapi' 2>/dev/null; then
          warn "$unit ($scope): $prog cannot import fastapi, which Atlas needs ($prog -m pip install fastapi, or uv pip install --python $prog fastapi)"
        fi
      else
        warn "$unit ($scope) runs $prog ($("$prog" -V 2>&1 || echo unknown)); engram needs Python 3.10+. Point its ExecStart at a newer interpreter (or re-run with ENGRAM_PYTHON=/path/to/python3.12 for the units install.sh writes)"
        PREFLIGHT_FAIL=1
      fi;;
  esac
done
if [[ -z "${ENGRAM_PYTHON:-}" && -n "$DAEMON_PY" ]]; then
  export ENGRAM_PYTHON="$DAEMON_PY"
  say "install.sh keeps the daemon's interpreter: ENGRAM_PYTHON=$DAEMON_PY"
fi
say "install.sh --yes --daemon $DAEMON ${INSTALL_ARGS[*]:-}"

# ── 3/4. what else will happen ─────────────────────────────────────────────────
OVR_FILES=()
[[ -d "$OVERRIDES" ]] && mapfile -t OVR_FILES < <(cd "$OVERRIDES" && find . -type f | sed 's|^\./||' | sort)
((${#OVR_FILES[@]})) && say "local overrides to restore after install: ${OVR_FILES[*]}"
ATLAS_BUILD=0
if ((${#ATLAS_UNITS[@]})); then
  if [[ ! -f "$REPO/atlas/dist/index.html" ]] || ! git diff --quiet "$OLD" "$NEW" -- atlas/; then ATLAS_BUILD=1; fi
  for entry in "${ATLAS_UNITS[@]}"; do
    say "Atlas (${entry#* }, ${entry%% *}): $( ((ATLAS_BUILD)) && echo 'rebuild + restart' || echo 'restart (frontend unchanged)')"
  done
fi
API_SCOPE=""
scope="$(unit_scope engram-api.service)"
if [[ -n "$scope" ]] && sctl "$scope" is-active --quiet engram-api.service 2>/dev/null; then
  API_SCOPE="$scope"
  say "Rust API (engram-api.service, $API_SCOPE): restart"
fi

if ((!APPLY)); then
  ((PREFLIGHT_FAIL)) && warn "preflight: --apply will refuse until the unit(s) above are fixed"
  say "dry-run: nothing changed. Re-run with --apply."
  exit 0
fi
((PREFLIGHT_FAIL)) && die "preflight failed (see above); nothing was pulled or installed"

# ── apply ─────────────────────────────────────────────────────────────────────
[[ "$OLD" != "$NEW" ]] && git merge -q --ff-only "$NEW"
"$INSTALL" --yes --daemon "$DAEMON" "${INSTALL_ARGS[@]}"

if ((${#OVR_FILES[@]})); then
  cp -a "$OVERRIDES/." "$CLAUDE/"
  say "restored ${#OVR_FILES[@]} local override(s)"
fi

# restart_in <scope> <unit> — a system unit needs root; say how instead of failing the update.
restart_in() {
  sctl "$1" restart "$2" 2>/dev/null && return 0
  if [[ "$1" == system ]]; then warn "could not restart $2 (system unit): run sudo systemctl restart $2"
  else warn "could not restart $2: systemctl --user restart $2"; fi
}
if ((${#ATLAS_UNITS[@]})); then
  if ((ATLAS_BUILD)); then
    # npm ci, not install: package.json pins "latest", only the lockfile is reproducible.
    (cd "$REPO/atlas" && npm ci --ignore-scripts --no-audit --no-fund >/dev/null && npm run build >/dev/null) \
      || die "Atlas build failed; the running Atlas still serves the previous dist/"
  fi
  for entry in "${ATLAS_UNITS[@]}"; do restart_in "${entry%% *}" "${entry#* }"; done
fi
[[ -n "$API_SCOPE" ]] && restart_in "$API_SCOPE" engram-api.service

# ── 5. verify at the user layer ────────────────────────────────────────────────
fail=0
HOOK="$(jq -r '.hooks.UserPromptSubmit[]?.hooks[]?.command' "$CLAUDE/settings.json" 2>/dev/null \
        | grep -E 'engram-recall-hook|memory-recall-inject' | head -1 || true)"
if [[ -z "$HOOK" ]]; then
  warn "no engram recall hook registered in settings.json"; fail=1
else
  SID="update-probe-$(date +%s%N)"
  OUT="$(printf '{"prompt":"how is the engram memory recall and graph configured on this machine","session_id":"%s","cwd":"%s"}' \
         "$SID" "$HOME" | timeout 30 $HOOK 2>/dev/null || true)"
  rm -f "$CLAUDE"/logs/*recall-inject/"$SID".json
  MEMS="$(sed '/Graph facts/,$d' <<<"$OUT" | grep -c '^- ' || true)"
  FACTS="$(sed -n '/Graph facts/,$p' <<<"$OUT" | grep -c '^- ' || true)"
  if ((MEMS > 0)); then say "recall hook ($(basename "${HOOK%% *}")): $MEMS memories, $FACTS graph facts"
  else warn "recall hook ($HOOK) injected NOTHING for a probe prompt"; fail=1; fi
fi
if ((${#ATLAS_UNITS[@]})); then
  for _ in $(seq 1 30); do curl -sf -o /dev/null -m 2 http://127.0.0.1:8765/login && break; sleep 1; done
  if curl -sf -o /dev/null -m 2 http://127.0.0.1:8765/login; then say "Atlas: up on 127.0.0.1:8765"
  else warn "Atlas did not come back (journalctl -u <unit>, or --user)"; fail=1; fi
fi

[[ -n "$STASHED" ]] && say "your stashed changes: git -C $REPO stash list (re-apply with git stash apply ${STASHED:0:12})"
if ((fail)); then
  # install.sh directly: update.sh would just pull the new commits again
  warn "update finished with problems. Roll back: git -C $REPO reset --hard ${OLD:0:12} && $INSTALL --yes --daemon $DAEMON"
  exit 1
fi
say "updated ${OLD:0:7} -> $(git rev-parse --short HEAD)"
