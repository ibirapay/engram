#!/usr/bin/env bash
# test_update.sh — update.sh must be safe by default and restore local overrides.
#
# Covered:
#   1. dry-run (the default) changes nothing: HEAD, files and the install all untouched;
#   2. a dirty tree, a non-default branch and a diverged branch are refused;
#   3. --apply fast-forwards, runs the installer with the detected daemon mode, and
#      copies ~/.claude/engram-local-overrides/* back over what the install wrote;
#   4. units are found in the system scope too (a stub systemctl), a unit on Python < 3.10
#      or with a missing ExecStart program is reported and stops --apply, and install.sh is
#      given the daemon unit's interpreter unless ENGRAM_PYTHON is set;
#   5. --branch deploys a named branch (only when it is checked out); --stash stashes
#      local edits on --apply (and keeps them stashed) instead of refusing.
# The real install.sh is replaced (ENGRAM_INSTALL_CMD) by a stub that records its
# arguments and overwrites the overridden file, exactly as a reinstall does.
set -uo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
fails=0
ok()  { printf '  ✅ %s\n' "$1"; }
bad() { printf '  ❌ %s\n' "$1"; fails=$((fails + 1)); }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
git init -q --bare -b main "$T/origin.git"
git clone -q "$T/origin.git" "$T/seed" 2>/dev/null
cp "$REPO/update.sh" "$T/seed/" && touch "$T/seed/install.sh" && chmod +x "$T/seed/install.sh"
git -C "$T/seed" add -A && git -C "$T/seed" -c user.email=t@t -c user.name=t commit -qm base
git -C "$T/seed" push -q origin main
git clone -q "$T/origin.git" "$T/work"
echo new > "$T/seed/NEW" && git -C "$T/seed" add NEW \
  && git -C "$T/seed" -c user.email=t@t -c user.name=t commit -qm "new upstream commit" && git -C "$T/seed" push -q origin main

C="$T/home/.claude"; mkdir -p "$C/commands" "$C/engram-local-overrides/commands"
echo '{}' > "$C/settings.json"
echo "my customised command" > "$C/engram-local-overrides/commands/custom.md"
cat > "$T/install-stub" <<EOF
#!/usr/bin/env bash
echo "\$*" > "$T/install-args"
echo "\${ENGRAM_PYTHON:-}" > "$T/install-python"
echo "repo copy" > "$C/commands/custom.md"
EOF
chmod +x "$T/install-stub"
# A stub systemctl over $T/units/{user,system}/<unit> files: the sandbox must never see
# (let alone restart) the real engram units of whoever runs the test, in either scope.
# <unit>.enabled / <unit>.active mark state; every restart is logged.
mkdir -p "$T/units/user" "$T/units/system"
cat > "$T/systemctl" <<EOF
#!/usr/bin/env bash
scope=system; [[ "\$1" == --user ]] && { scope=user; shift; }
dir="$T/units/\$scope"; verb="\$1"; shift
case "\$verb" in
  cat) [[ -f "\$dir/\$1" ]] && cat "\$dir/\$1";;
  list-unit-files) for f in "\$dir"/engram*.service; do [[ -f "\$f" ]] && echo "\$(basename "\$f") enabled"; done; true;;
  is-enabled) [[ -e "\$dir/\$1.enabled" ]];;
  is-active) [[ "\$1" == --quiet ]] && shift; [[ -e "\$dir/\$1.active" ]];;
  restart) echo "\$scope \$1" >> "$T/restarts";;
  *) exit 1;;
esac
EOF
chmod +x "$T/systemctl"
run() { (cd "$T/work" && HOME="$T/home" ENGRAM_CLAUDE_HOME="$C" ENGRAM_INSTALL_CMD="$T/install-stub" \
        ENGRAM_SYSTEMCTL="$T/systemctl" ENGRAM_PYTHON="${ENGRAM_PYTHON_FOR_TEST:-}" \
        ./update.sh "$@" >"$T/out" 2>&1); }

# ── 1. dry-run changes nothing ───────────────────────────────────────────────
before="$(git -C "$T/work" rev-parse HEAD)"
run && grep -q "new upstream commit" "$T/out" \
  && ok "dry-run lists the incoming commit" || { bad "dry-run did not list the commit"; cat "$T/out"; }
[[ "$(git -C "$T/work" rev-parse HEAD)" == "$before" && ! -e "$T/work/NEW" && ! -e "$T/install-args" ]] \
  && ok "dry-run moved nothing and did not run the installer" || bad "dry-run changed state"

# ── 2. refusals ──────────────────────────────────────────────────────────────
echo dirty >> "$T/work/update.sh"
run --apply; rc=$?
((rc != 0)) && grep -q "uncommitted changes" "$T/out" && ok "refuses a dirty tree" || bad "dirty tree not refused"
git -C "$T/work" checkout -q -- update.sh
git -C "$T/work" switch -q -c feature
run --apply; rc=$?
((rc != 0)) && grep -q "default branch only" "$T/out" && ok "refuses a non-default branch" || bad "branch not refused"
git -C "$T/work" switch -q main
echo local > "$T/work/LOCAL" && git -C "$T/work" add LOCAL \
  && git -C "$T/work" -c user.email=t@t -c user.name=t commit -qm local
run --apply; rc=$?
((rc != 0)) && grep -q "diverged" "$T/out" && ok "refuses a diverged branch" || bad "diverged branch not refused"
git -C "$T/work" reset -q --hard "$before"

# ── 3. apply: fast-forward, detected daemon mode, overrides restored ─────────
run --apply
[[ -e "$T/work/NEW" ]] && ok "--apply fast-forwarded to origin" || bad "--apply did not pull"
grep -q -- "--yes --daemon none" "$T/install-args" 2>/dev/null \
  && ok "installer ran with the detected daemon mode (none)" || bad "installer args: $(cat "$T/install-args" 2>/dev/null)"
[[ "$(cat "$C/commands/custom.md")" == "my customised command" ]] \
  && ok "local override restored over the reinstalled copy" || bad "override lost: $(cat "$C/commands/custom.md")"
grep -q "Atlas" "$T/out" && bad "sandbox saw a real Atlas service" || ok "sandbox is isolated from the user's services"
grep -q "injected NOTHING\|no engram recall hook" "$T/out" \
  && ok "verify step reports the missing hook instead of passing" || bad "verify did not flag a missing hook"

# ── 4. units in the system scope, and the interpreter preflight ──────────────
# Two stand-in interpreters: one answers the 3.10+ check, one is "3.9".
mkdir -p "$T/py"
printf '#!/usr/bin/env bash\nexit 0\n' > "$T/py/python3.12"
printf '#!/usr/bin/env bash\ncase "$*" in -V) echo "Python 3.9.18";; *) exit 1;; esac\n' > "$T/py/python3.9"
chmod +x "$T/py/python3.12" "$T/py/python3.9"
unit() { printf '[Service]\nExecStart=%s\n' "$3" > "$T/units/$1/$2"; }
unit system engram-api.service "/usr/bin/true serve"
touch "$T/units/system/engram-api.service.active"
unit system engram-daemon.service "$T/py/python3.9 $C/engram-daemon.py --loop"
touch "$T/units/system/engram-daemon.service.enabled"
rm -f "$T/install-args" "$T/restarts"
run; rc=$?
((rc == 0)) && grep -q "engram-daemon.service (system) runs $T/py/python3.9 (Python 3.9.18)" "$T/out" \
  && grep -q "apply will refuse" "$T/out" \
  && ok "dry-run reports a unit on Python 3.9" || { bad "3.9 unit not reported"; cat "$T/out"; }
grep -q "Rust API (engram-api.service, system): restart" "$T/out" \
  && ok "the API is found in the system scope" || bad "system API not found: $(cat "$T/out")"
run --apply; rc=$?
((rc != 0)) && grep -q "preflight failed" "$T/out" && [[ ! -e "$T/install-args" ]] \
  && ok "--apply refuses while a unit runs Python < 3.10" || bad "preflight did not stop --apply"
unit system engram-daemon.service "$T/py/python3.12 $C/engram-daemon.py --loop"
unit system engram-ui.service "/nonexistent/python3 /srv/atlas/atlas_api.py"
run; grep -q "engram-ui.service (system) runs /nonexistent/python3, which is missing" "$T/out" \
  && ok "a missing ExecStart program is reported" || bad "missing program not reported: $(cat "$T/out")"
grep -q "Atlas (engram-ui.service, system)" "$T/out" \
  && ok "an Atlas unit is found by its ExecStart, in the system scope" || bad "Atlas unit not found"
rm -f "$T/units/system/engram-ui.service"
run --apply; rc=$?
grep -q -- "--yes --daemon systemd" "$T/install-args" 2>/dev/null \
  && ok "a system engram-daemon.service means --daemon systemd" || bad "daemon mode: $(cat "$T/install-args" 2>/dev/null)"
[[ "$(cat "$T/install-python" 2>/dev/null)" == "$T/py/python3.12" ]] \
  && ok "install.sh keeps the daemon unit's interpreter (ENGRAM_PYTHON)" || bad "ENGRAM_PYTHON: $(cat "$T/install-python" 2>/dev/null)"
grep -qx "system engram-api.service" "$T/restarts" 2>/dev/null \
  && ok "the API is restarted in its own (system) scope" || bad "restarts: $(cat "$T/restarts" 2>/dev/null)"
ENGRAM_PYTHON_FOR_TEST=/opt/py/python3.13 run --apply
[[ "$(cat "$T/install-python" 2>/dev/null)" == /opt/py/python3.13 ]] \
  && ok "an explicit ENGRAM_PYTHON wins" || bad "ENGRAM_PYTHON override lost: $(cat "$T/install-python")"
rm -f "$T/units/system/engram-api.service" "$T/units/system/engram-api.service.active" \
      "$T/units/system/engram-daemon.service" "$T/units/system/engram-daemon.service.enabled"

# ── 5. --branch and --stash ──────────────────────────────────────────────────
git -C "$T/seed" switch -q -c release && echo rel > "$T/seed/REL" && git -C "$T/seed" add REL \
  && git -C "$T/seed" -c user.email=t@t -c user.name=t commit -qm "release commit" && git -C "$T/seed" push -q origin release
run --branch release --apply; rc=$?
((rc != 0)) && grep -q "switch first (git switch release)" "$T/out" \
  && ok "--branch refuses when another branch is checked out" || bad "--branch on main not refused"
git -C "$T/work" fetch -q origin release && git -C "$T/work" switch -q -c release --track origin/release 2>/dev/null \
  && git -C "$T/work" reset -q --hard "origin/release~1"
run --apply; rc=$?
((rc != 0)) && grep -q -- "--branch release" "$T/out" \
  && ok "a non-default branch is refused without --branch, naming the flag" || bad "branch hint: $(cat "$T/out")"
run --branch release --apply; rc=$?
[[ -e "$T/work/REL" ]] \
  && ok "--branch deploys the named branch" || { bad "--branch did not deploy"; cat "$T/out"; }
git -C "$T/work" reset -q --hard "origin/release~1"
echo edit >> "$T/work/NEW"
run --branch release --stash; rc=$?
((rc == 0)) && ! git -C "$T/work" diff --quiet && [[ -z "$(git -C "$T/work" stash list)" ]] \
  && ok "--stash in a dry run stashes nothing" || bad "dry-run --stash changed the tree"
run --branch release --stash --apply; rc=$?
[[ -e "$T/work/REL" ]] && git -C "$T/work" stash list | grep -q engram-update- \
  && grep -q "NOT re-applied" "$T/out" \
  && ok "--stash keeps the edits in a stash and updates" || { bad "--stash --apply"; cat "$T/out"; }

((fails == 0)) && echo "update.sh: all checks passed" || { echo "update.sh: $fails check(s) failed"; exit 1; }
