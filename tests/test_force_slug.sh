#!/usr/bin/env bash
# Store precedence through the real writer (save_memory.sh), with an engram.env pin:
#   - only CLAUDE_MEMORY_SLUG set  -> the operator's pin wins (upstream's documented order:
#     engram.env pin > $CLAUDE_MEMORY_SLUG > $HOME default)
#   - ENGRAM_FORCE_SLUG set        -> the named store wins (the pipeline's Codex-store
#     graduation loop uses it); a value that is not one path component is refused
#   - the save line engram_codex.py writes into AGENTS.md sets only CLAUDE_MEMORY_SLUG, so on a
#     pinned install it lands in the pin (the store Codex recall reads)
# Everything lives under a throwaway HOME.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail(){ echo "FAIL test_force_slug — $1"; exit 1; }

H="$(mktemp -d)"; trap 'rm -rf "$H"' EXIT
mkdir -p "$H/.claude/projects/-pinned-store/memory" "$H/.claude/projects/-named-store/memory"
cp "$ROOT"/bin/*.sh "$ROOT"/bin/*.py "$H/.claude/" 2>/dev/null
printf 'export CLAUDE_MEMORY_SLUG=-pinned-store\n' > "$H/.claude/engram.env"
body() { printf -- '---\nname: %s\ndescription: d %s\nmetadata:\n  type: project\n---\nbody of %s\n' "$1" "$1" "$1"; }
save() {   # save <file> [VAR=value ...]  — run the writer with a clean slug environment
    local f="$1"; shift
    body "${f%.md}" | env -u CLAUDE_MEMORY_SLUG -u ENGRAM_FORCE_SLUG HOME="$H" "$@" \
        bash "$H/.claude/save_memory.sh" "$f" "d ${f%.md}" >/dev/null 2>&1 || fail "save_memory.sh failed for $f"
}
in_store() { [[ -f "$H/.claude/projects/$1/memory/$2" ]]; }

save project_caller.md CLAUDE_MEMORY_SLUG=-named-store
in_store -pinned-store project_caller.md || fail "CLAUDE_MEMORY_SLUG alone must not beat the engram.env pin"
in_store -named-store project_caller.md && fail "CLAUDE_MEMORY_SLUG alone leaked into the named store"

save project_forced.md ENGRAM_FORCE_SLUG=-named-store CLAUDE_MEMORY_SLUG=-named-store
in_store -named-store project_forced.md || fail "ENGRAM_FORCE_SLUG must land in the forced store"
in_store -pinned-store project_forced.md && fail "forced save also landed in the pinned store"

save project_default.md
in_store -pinned-store project_default.md || fail "with no slug env the pin must apply"

# A forced slug that is not one path component is refused and writes nothing.
for bad in ../../escaped ../x a/b .. .; do
    body project_bad | env -u CLAUDE_MEMORY_SLUG HOME="$H" ENGRAM_FORCE_SLUG="$bad" \
        bash "$H/.claude/save_memory.sh" project_bad.md "d" >/dev/null 2>&1 && fail "ENGRAM_FORCE_SLUG='$bad' must be refused"
done
[[ -e "$H/escaped" || -e "$H/.claude/projects/x" ]] && fail "a refused slug still wrote outside projects/"
in_store -pinned-store project_bad.md && fail "a refused slug fell back to the pin"

# The AGENTS.md save line (as engram_codex.py renders it) must not force: with a pin and a
# nearest store, its save lands in the pin, the store recall reads.
line="$(python3 -I - "$H/.claude" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
import engram_codex as c
p = c.Paths(sys.argv[1], sys.argv[1] + "/codex")
print(next(l for l in c.agents_block(p).splitlines() if "save_memory.sh" in l and "<type>" in l))
PY
)" || fail "could not render the AGENTS.md block"
case "$line" in *ENGRAM_FORCE_SLUG*) fail "AGENTS.md save line must not use ENGRAM_FORCE_SLUG (pin stays authoritative for Codex)";; esac
save project_codexline.md CLAUDE_MEMORY_SLUG=-named-store
in_store -pinned-store project_codexline.md || fail "AGENTS.md-style save must land in the pin"

echo "ok test_force_slug — pin wins over CLAUDE_MEMORY_SLUG; ENGRAM_FORCE_SLUG wins over the pin"
