#!/usr/bin/env bash
# test_install_codex_register.sh — install.sh's codex_register must be a silent
# no-op unless Codex is wanted AND present, and must call engram_codex.py when it is.
#
# The function is extracted and driven directly (like test_install_hermes.sh);
# running the whole installer would build real venvs and, with a `codex` on PATH,
# touch a real Codex config.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
export HOME="$T" CODEX_HOME="$T/.codex"
mkdir -p "$T/bin" "$T/.claude"
CLAUDE="$T/.claude"; CALLS="$T/calls"; : > "$CALLS"
# stand-in for engram_codex.py: records how install.sh invoked it
cat > "$CLAUDE/engram_codex.py" <<PY
import sys
open("$CALLS", "a").write(" ".join(sys.argv[1:]) + "\\n")
PY
printf '#!/bin/sh\nexit 0\n' > "$T/bin/codex"; chmod +x "$T/bin/codex"

say()  { :; }
warn() { printf 'WARN %s\n' "$*" >> "$T/warns"; }
eval "$(sed -n '/^codex_register()/,/^}/p' "$REPO/install.sh")"
declare -F codex_register >/dev/null || { bad "codex_register not found in install.sh"; exit 1; }

# a PATH with python3 but no codex
NOCODEX="$T/nocodex"; mkdir -p "$NOCODEX"; ln -s "$(command -v python3)" "$NOCODEX/python3"
BASEPATH="$PATH"

WANT_CODEX=no; PATH="$T/bin:$BASEPATH"; codex_register
[[ ! -s "$CALLS" ]] && ok "--no-codex: does nothing even with codex on PATH" || bad "--no-codex still called engram_codex.py"

WANT_CODEX=auto; PATH="$NOCODEX"; codex_register; rc=$?
[[ $rc -eq 0 && ! -s "$CALLS" && ! -s "$T/warns" ]] && ok "auto + no codex: silent no-op, returns 0" || bad "auto + no codex: rc=$rc"

WANT_CODEX=yes; PATH="$NOCODEX"; codex_register; rc=$?
[[ $rc -eq 0 && ! -s "$CALLS" && -s "$T/warns" ]] && ok "--codex + no codex: warns, returns 0" || bad "--codex + no codex: rc=$rc"

WANT_CODEX=auto; PATH="$T/bin:$BASEPATH"; codex_register
grep -q -- "^install --engram-home $CLAUDE\$" "$CALLS" \
    && ok "auto + codex present: runs engram_codex.py install" || bad "engram_codex.py install not run: $(cat "$CALLS")"

[[ $fails -eq 0 ]] && echo "all codex_register checks passed" || { echo "$fails check(s) failed"; exit 1; }
