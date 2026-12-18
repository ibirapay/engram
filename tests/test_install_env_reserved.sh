#!/usr/bin/env bash
# test_install_env_reserved.sh — install.sh refuses an existing engram.env that assigns a
# shell-reserved variable (UID, EUID, PPID, SHELLOPTS, BASHOPTS, BASH_VERSINFO,
# POSIXLY_CORRECT) BEFORE it places any file. Without the preflight, `source "$ENVF"`
# further down aborts the install mid-way under `set -e` with a bare bash error (or, for
# POSIXLY_CORRECT, silently switches the installer to POSIX mode).
# A bare `export UID` sets nothing and must keep installing.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()   { printf '  ✅ %s\n' "$1"; }
bad()  { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

run_install() {   # run_install <home>
    local h="$1"
    # same sandbox as test_install_store_slug.sh: no Rust build, no Codex wiring, no daemon
    HOME="$h" ENGRAM_CLAUDE_HOME="$h/.claude" CODEX_HOME="$h/.codex" ENGRAM_RUST_BUILD=skip \
        "$REPO/install.sh" --no-graph --no-vector --no-codex --daemon none \
        --backend claude --storage local --yes >"$h/install.log" 2>&1
}

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
i=0
for line in 'UID=0' 'export EUID=1' 'export -- PPID=1' 'SHELLOPTS=errexit' 'BASHOPTS=nullglob' \
            'BASH_VERSINFO=1' 'POSIXLY_CORRECT=1' 'POSIXLY_CORRECT='; do
    i=$((i + 1)); h="$T/h$i"; mkdir -p "$h/.claude"
    printf '# operator pins\nCLAUDE_MEMORY_SLUG=-pinned-store\n%s\nexport OTHER_VAR\n' "$line" > "$h/.claude/engram.env"
    before="$(cat "$h/.claude/engram.env")"
    run_install "$h"; rc=$?
    name="${line#export }"; name="${name#-- }"; name="${name%%=*}"
    if [[ $rc -eq 1 ]]; then ok "[$line] exits 1"; else bad "[$line] exit status $rc, want 1"; fi
    if grep -q "engram.env line 3: assignment to a shell-reserved variable: $line" "$h/install.log"; then
        ok "[$line] message names the file, line 3 and the line"
    else bad "[$line] message missing"; cat "$h/install.log"; fi
    grep -q 'Nothing was installed or changed' "$h/install.log" || bad "[$line] no 'nothing changed' note"
    # nothing placed: no engine script, no store, no settings, engram.env untouched
    placed="$(find "$h/.claude" -mindepth 1 ! -name engram.env | head -3)"
    if [[ -z "$placed" ]]; then ok "[$line] placed no file"; else bad "[$line] placed files: $placed"; fi
    [[ "$(cat "$h/.claude/engram.env")" == "$before" ]] && ok "[$line] engram.env untouched" || bad "[$line] engram.env changed"
done

# a bare export of the same names sets nothing: the install goes through and keeps the pin
h="$T/bare"; mkdir -p "$h/.claude"
printf 'CLAUDE_MEMORY_SLUG=-pinned-store\nexport UID EUID PPID SHELLOPTS BASHOPTS BASH_VERSINFO POSIXLY_CORRECT\nUID_MAP=1\n' \
    > "$h/.claude/engram.env"
if run_install "$h"; then ok "bare 'export UID ...' and UID_MAP=1 install fine"
else bad "bare export of reserved names was refused"; cat "$h/install.log"; fi
[[ -d "$h/.claude/projects/-pinned-store/memory" ]] && ok "the pinned store was created" || bad "pinned store missing"

# no engram.env at all: the preflight is a no-op
h="$T/none"; mkdir -p "$h"
if run_install "$h"; then ok "no engram.env installs fine"; else bad "install failed without engram.env"; cat "$h/install.log"; fi

echo "── test_install_env_reserved: $([[ $fails -eq 0 ]] && echo PASS || echo "FAIL ($fails)") ──"
exit $((fails > 0))
