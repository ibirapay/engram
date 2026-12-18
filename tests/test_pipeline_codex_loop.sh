#!/usr/bin/env bash
# memory_pipeline.sh's Codex-store graduation loop, end to end with stubbed stages:
#   - for every store `memory_harvest.py --codex-stores` lists (except the pipeline's own default
#     store, which the plain stage-apply run already covers) stage-apply runs ONCE with
#     ENGRAM_FORCE_SLUG and CLAUDE_MEMORY_SLUG both set to that store, even on a pinned install
#   - the loop sets them per store whether the caller exported ENGRAM_FORCE_SLUG alone, set it to
#     "", or did not set it
# memory_harvest.py, memory_stage_apply.py, memory_skill_autoinstall.py and memory_ai.py are
# stubs that record what they saw; memory_lib.sh and memory_pipeline.sh are the real files.
# Everything lives under a throwaway HOME.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail(){ echo "FAIL test_pipeline_codex_loop — $1"; exit 1; }

H="$(mktemp -d)"; trap 'rm -rf "$H"' EXIT
C="$H/.claude"; mkdir -p "$C"
cp "$ROOT/bin/memory_lib.sh" "$ROOT/bin/memory_pipeline.sh" "$C/"
REC="$H/stage_apply.rec"
printf '#!/usr/bin/env python3\nimport sys\nprint("true" if "local_enabled" in sys.argv else "")\n' > "$C/memory_ai.py"
printf '#!/usr/bin/env python3\nimport sys\nif "--codex-stores" in sys.argv:\n    print("\\n".join(l for l in open(__import__("os").environ["STUB_STORES"]).read().split("\\n")))\n' > "$C/memory_harvest.py"
printf '#!/usr/bin/env python3\n' > "$C/memory_skill_autoinstall.py"
cat > "$C/memory_stage_apply.py" <<'PY'
#!/usr/bin/env python3
import os, sys
def show(name):
    return "<unset>" if name not in os.environ else repr(os.environ[name])
with open(os.environ["STUB_REC"], "a") as f:
    f.write(f"args={' '.join(sys.argv[1:])} force={show('ENGRAM_FORCE_SLUG')} slug={show('CLAUDE_MEMORY_SLUG')}\n")
PY

STORES="$H/stores"
run() {   # run <engram.env contents or ""> [VAR=value ...]  -> records in $REC
    : > "$REC"
    printf '%s' "$1" > "$C/engram.env"; shift
    env -u CLAUDE_MEMORY_SLUG -u ENGRAM_FORCE_SLUG HOME="$H" STUB_REC="$REC" STUB_STORES="$STORES" "$@" \
        bash "$C/memory_pipeline.sh" >/dev/null 2>&1 || fail "pipeline exited non-zero"
}
has() { grep -qxF -- "$1" "$REC" || { echo "--- recorded:"; cat "$REC"; fail "$2 (wanted: $1)"; }; }
lacks() { ! grep -qF -- "$1" "$REC" || { echo "--- recorded:"; cat "$REC"; fail "$2 (unwanted: $1)"; }; }
count() { [[ "$(wc -l < "$REC")" == "$1" ]] || { echo "--- recorded:"; cat "$REC"; fail "expected $1 stage-apply runs"; }; }

printf -- '-pinned\n-store-a\n\n-store-b\n' > "$STORES"

# 1. pinned install: each non-default Codex store is forced; the pinned default is not repeated.
run 'export CLAUDE_MEMORY_SLUG=-pinned
'
count 3
has "args=--apply force=<unset> slug='-pinned'" "the plain run uses the pin, nothing forced"
has "args=--apply force='-store-a' slug='-store-a'" "-store-a must run forced with matching CLAUDE_MEMORY_SLUG"
has "args=--apply force='-store-b' slug='-store-b'" "-store-b must run forced with matching CLAUDE_MEMORY_SLUG"
lacks "force='-pinned'" "the default store must not be graduated twice"

# 1b. bare-form pin (no `export`): the plain run's Python child never sees it and graduates the
#     HOME-derived store, so -pinned must be a forced loop store or its staging is never processed.
run 'CLAUDE_MEMORY_SLUG=-pinned
'
count 4
has "args=--apply force=<unset> slug=<unset>" "the plain run cannot see an unexported pin"
has "args=--apply force='-pinned' slug='-pinned'" "a bare-form pin's staging must be graduated"
has "args=--apply force='-store-a' slug='-store-a'" "-store-a forced"
has "args=--apply force='-store-b' slug='-store-b'" "-store-b forced"

# 2. ENGRAM_FORCE_SLUG set alone (no CLAUDE_MEMORY_SLUG): memory_lib.sh makes it the default
#    store; the loop still forces each other Codex store.
run 'export CLAUDE_MEMORY_SLUG=-pinned
' ENGRAM_FORCE_SLUG=-named
count 4
has "args=--apply force='-named' slug='-named'" "a forced default store applies to the plain run"
has "args=--apply force='-pinned' slug='-pinned'" "-pinned is no longer the default, so it is a loop store"
has "args=--apply force='-store-a' slug='-store-a'" "the loop overrides the inherited force per store"
has "args=--apply force='-store-b' slug='-store-b'" "the loop overrides the inherited force per store"

# 3. ENGRAM_FORCE_SLUG="" is the same as unset for the plain run; the loop still forces.
run 'export CLAUDE_MEMORY_SLUG=-pinned
' ENGRAM_FORCE_SLUG=
count 3
has "args=--apply force='' slug='-pinned'" "an empty force must not override the pin"
has "args=--apply force='-store-a' slug='-store-a'" "the loop forces even when the caller's force is empty"
has "args=--apply force='-store-b' slug='-store-b'" "the loop forces even when the caller's force is empty"

# 4. no pin: the default store is the HOME-derived one and is skipped when listed.
HOME_SLUG="$(printf '%s' "$H" | sed 's|/|-|g')"
printf -- '%s\n-store-a\n' "$HOME_SLUG" > "$STORES"
run ''
count 2
has "args=--apply force=<unset> slug=<unset>" "the plain run with no pin and no env"
has "args=--apply force='-store-a' slug='-store-a'" "-store-a forced"

# 5. --dry never passes --apply, in the loop either.
: > "$REC"; printf '' > "$C/engram.env"
env -u CLAUDE_MEMORY_SLUG -u ENGRAM_FORCE_SLUG HOME="$H" STUB_REC="$REC" STUB_STORES="$STORES" \
    bash "$C/memory_pipeline.sh" --dry >/dev/null 2>&1 || fail "--dry pipeline exited non-zero"
lacks "--apply" "--dry must not pass --apply"
has "args= force='-store-a' slug='-store-a'" "the loop still forces under --dry"

echo "ok — pipeline Codex-store loop forces ENGRAM_FORCE_SLUG=CLAUDE_MEMORY_SLUG per store (pin, force alone, empty force, no pin, --dry)"
