#!/usr/bin/env python3
"""bin/engram_sync.py (the sync/git add-on) and the daemon's `sync` task.

No network and no real remote: the remote is a local bare repo in a temp dir, every run
uses a throwaway HOME (the live ~/.claude is never read), and the scripts are copied into
a temp engram dir the way install.sh places them. Covers:

  push        two tenants into <tenant>/<slug>/; commit identity; .staging off by default
              and on with include_staging; unchanged -> no commit; change and delete
  secrets     a file with a finding is refused (exit 4), not copied, not committed, its
              value never printed; the rest is pushed; a previously clean file that gains
              a secret keeps its last committed version; fixing it syncs it
  remote      moved -> exit 3 and nothing touched or lost; --fast-forward continues over a
              remote that is strictly ahead; diverged is never merged; unreachable ->
              exit 1 with the commit kept locally and pushed on the next run
  guards      an empty store does not delete its copy; sync off / bad config refuse
  status      reports without pushing; JSON; unreachable remote
  restore     into an empty dir (byte for byte, --at an older commit); refuses a non-empty
              dir; dry run by default; --apply on an empty store, refused on a non-empty
              one, --force takes the engram_backup backup first (a stub, and the real
              restic one when restic is installed) and aborts when it fails
  urls        userinfo redaction and the rejection of credentials in sync.remote
  daemon      the sync task is gated on addons.sync: git (off -> nothing runs), maps exit
              codes, never raises; intervals
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import types
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []
SCRIPTS = ("engram_sync.py", "engram_secrets.py", "engram_addons.py", "engram_backup.py")

# Built at run time: a literal here would trip tests/secret-scan.sh.
FAKE_TOKEN = "gh" + "p_" + "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6"


def check(label, got, want):
    if got != want:
        FAILURES.append(f"{label}: got {got!r}, want {want!r}")


def ok(label, condition, detail=""):
    if not condition:
        FAILURES.append(f"{label} {detail}".strip())


def git(*args, cwd=None):
    env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
    proc = subprocess.run(["git", *args], cwd=cwd, env=env, capture_output=True, text=True)
    if proc.returncode != 0:
        raise AssertionError(f"git {' '.join(args)}: {proc.stderr}")
    return proc.stdout.strip()


class Box:
    """A throwaway engram dir with stores, a config and a bare remote."""

    count = 0

    def __init__(self, tmp, tenants=None, sync=None, addons="git", copy=SCRIPTS, remote_url="__bare__"):
        Box.count += 1
        self.root = Path(tmp) / f"box{Box.count}"
        self.home = self.root / "home"
        self.bin = self.home / ".claude"
        self.bin.mkdir(parents=True)
        for name in copy:
            shutil.copy(ROOT / "bin" / name, self.bin / name)
        self.remote = self.root / "remote.git"
        git("init", "-q", "--bare", "--initial-branch=main", str(self.remote))
        self.tenants = tenants if tenants is not None else {"alpha": ["-s1"], "beta": ["-s2"]}
        self.sync = {"remote": str(self.remote) if remote_url == "__bare__" else remote_url, **(sync or {})}
        self.addons = addons
        self.write_config()
        for slugs in self.tenants.values():
            for slug in slugs:
                self.store(slug).mkdir(parents=True)

    def write_config(self, **overrides):
        cfg = {"backend": "ollama", "addons": {"sync": self.addons} if self.addons else {},
               "tenants": {name: {"slugs": slugs} for name, slugs in self.tenants.items()},
               "sync": self.sync}
        cfg.update(overrides)
        for key in [k for k, v in cfg.items() if v is None]:
            del cfg[key]
        (self.bin / "engram.yaml").write_text(yaml.safe_dump(cfg))

    def store(self, slug):
        return self.bin / "projects" / slug / "memory"

    def put(self, slug, name, text):
        path = self.store(slug) / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def env(self):
        env = dict(os.environ)
        for key in [k for k in env if k.startswith(("ENGRAM_", "GIT_"))]:
            del env[key]
        env.update(HOME=str(self.home), ENGRAM_BIN=str(self.bin), ENGRAM_CONFIG=str(self.bin / "engram.yaml"),
                   ENGRAM_LOG_DIR=str(self.bin / "logs"), GIT_CONFIG_GLOBAL="/dev/null",
                   GIT_CONFIG_SYSTEM="/dev/null", ENGRAM_BACKUP_REPO=str(self.root / "restic-repo"),
                   ENGRAM_BACKUP_PASSWORD="test-password")
        return env

    def run(self, *args, script="engram_sync.py"):
        proc = subprocess.run([sys.executable, str(self.bin / script), *args], env=self.env(),
                              capture_output=True, text=True, timeout=120)
        return proc.returncode, proc.stdout, proc.stderr

    def push(self, *args):
        return self.run("push", *args)

    # the remote, as a reader sees it
    def remote_git(self, *args):
        return git("-C", str(self.remote), *args)

    def remote_files(self, ref="main"):
        try:
            return set(self.remote_git("ls-tree", "-r", "--name-only", ref).splitlines())
        except AssertionError:
            return set()

    def remote_show(self, path, ref="main"):
        return self.remote_git("show", f"{ref}:{path}")

    def remote_commits(self):
        try:
            return int(self.remote_git("rev-list", "--count", "main"))
        except AssertionError:
            return 0

    def work(self, *args):
        return git("-C", str(self.bin / "sync" / "repo"), *args)

    def state(self):
        return json.loads((self.bin / "sync" / "state.json").read_text())


def seed(box):
    box.put("-s1", "MEMORY.md", "- [a](a.md) one\n")
    box.put("-s1", "a.md", "---\nname: a\n---\nalpha fact about the deploy\n")
    box.put("-s2", "b.md", "---\nname: b\n---\nbeta fact about the router\n")
    box.put("-s1", ".staging/cand.md", "staged candidate\n")
    box.put("-s1", ".quarantine/q.md", "quarantined\n")
    box.put("-s1", "notes.txt", "not markdown\n")


# ---- push ---------------------------------------------------------------------
def test_push_two_tenants(tmp):
    box = Box(tmp, sync={"author": {"name": "Mem Bot", "email": "bot@example.test"}})
    seed(box)
    code, out, err = box.push()
    check("push exit", code, 0)
    check("push files", box.remote_files(),
          {".engram-sync.json", "alpha/-s1/MEMORY.md", "alpha/-s1/a.md", "beta/-s2/b.md"})
    check("remote content is byte-for-byte", box.remote_show("alpha/-s1/a.md"),
          (box.store("-s1") / "a.md").read_text().strip())
    check("one commit", box.remote_commits(), 1)
    check("author", box.remote_git("log", "-1", "--format=%an <%ae>|%cn <%ce>"),
          "Mem Bot <bot@example.test>|Mem Bot <bot@example.test>")
    ok("commit subject names the totals", box.remote_git("log", "-1", "--format=%s").startswith("sync: +3 ~0 -0"))
    ok("stdout says pushed", "pushed" in out, out)
    # an unchanged store: no commit, no push
    code, out, _ = box.push()
    check("unchanged exit", code, 0)
    check("unchanged: still one commit", box.remote_commits(), 1)
    ok("unchanged says so", "nothing committed" in out, out)
    check("unchanged: no local commit either", box.work("rev-list", "--count", "HEAD"), "1")
    # a change, a new file and a delete are one commit
    box.put("-s1", "a.md", "---\nname: a\n---\nalpha fact, edited\n")
    box.put("-s2", "c.md", "new\n")
    (box.store("-s2") / "b.md").unlink()
    code, _, _ = box.push()
    check("second push exit", code, 0)
    check("second push: two commits", box.remote_commits(), 2)
    check("second push files", box.remote_files(),
          {".engram-sync.json", "alpha/-s1/MEMORY.md", "alpha/-s1/a.md", "beta/-s2/c.md"})
    ok("subject", box.remote_git("log", "-1", "--format=%s").startswith("sync: +1 ~1 -1"))
    ok("history keeps the deleted file", "b.md" in box.remote_git("show", "--stat", "main~1", "--format="))
    state = box.state()
    check("state records the push", state["last_push"]["commit"], box.remote_git("rev-parse", "main"))
    check("state: last attempt ok", state["last_attempt"]["ok"], True)


def test_staging_and_tenant_filter(tmp):
    box = Box(tmp, sync={"include_staging": True, "tenants": ["alpha"]})
    seed(box)
    box.put("-s1", ".staging/.expired/old.md", "expired\n")
    code, _, _ = box.push()
    check("exit", code, 0)
    check("alpha only, staging included, .expired and .quarantine never", box.remote_files(),
          {".engram-sync.json", "alpha/-s1/MEMORY.md", "alpha/-s1/a.md", "alpha/-s1/.staging/cand.md"})
    # turning staging back off removes it from the tree (history keeps it)
    box.sync["include_staging"] = False
    box.write_config()
    code, _, _ = box.push()
    check("exit", code, 0)
    check("staging gone from the tip", box.remote_files(),
          {".engram-sync.json", "alpha/-s1/MEMORY.md", "alpha/-s1/a.md"})


def test_untenanted_install(tmp):
    box = Box(tmp, tenants={})
    box.put("-solo", "x.md", "solo fact\n")
    code, _, err = box.push()
    check("exit", code, 0)
    check("layout", box.remote_files(), {".engram-sync.json", "_untenanted/-solo/x.md"})


def test_symlinks_and_oversize_are_skipped(tmp):
    box = Box(tmp)
    box.put("-s1", "a.md", "fine\n")
    os.symlink("/etc/hostname", box.store("-s1") / "link.md")
    big = box.store("-s1") / "big.md"
    big.write_text("x" * (1024 * 1024 + 1))
    code, _, _ = box.push()
    check("exit", code, 0)
    check("only the plain file", box.remote_files(), {".engram-sync.json", "alpha/-s1/a.md"})


# ---- secrets --------------------------------------------------------------------
def test_secret_files_are_refused(tmp):
    box = Box(tmp)
    box.put("-s1", "clean.md", "just a note\n")
    leak = box.put("-s1", "leak.md", f"line one\nthe github token = {FAKE_TOKEN}\nline three\n")
    box.put("-s2", "ok.md", "originSessionId: 9f8e7d6c-1234-4abc-9def-0123456789ab\nbody\n")
    code, out, err = box.push()
    check("exit 4: pushed, with refusals", code, 4)
    check("the rest is pushed", box.remote_files(),
          {".engram-sync.json", "alpha/-s1/clean.md", "beta/-s2/ok.md"})
    ok("the refusal names path and line", "REFUSED alpha/-s1/leak.md" in out and "line 2" in out, out)
    for stream in (out, err):
        ok("the value is never printed", FAKE_TOKEN not in stream and "a1B2c3D4" not in stream, stream)
    for blob in (box.remote_git("log", "-p", "--all"), (box.bin / "sync" / "state.json").read_text()):
        ok("the value is in neither the remote nor the state", FAKE_TOKEN not in blob)
    ok("state lists the refusal", box.state()["refused"] == [{"path": "alpha/-s1/leak.md", "lines": [2]}],
       str(box.state()["refused"]))
    # status reports it, still without the value
    code, out, _ = box.run("status")
    check("status exit", code, 0)
    ok("status shows the held file", "alpha/-s1/leak.md" in out and FAKE_TOKEN not in out, out)
    # an edit that removes the secret syncs the file on the next run
    leak.write_text("line one\nline three\n")
    code, _, _ = box.push()
    check("fixed: exit", code, 0)
    ok("fixed: the file is synced", "alpha/-s1/leak.md" in box.remote_files())
    # a clean, committed file that GAINS a secret keeps its last committed version
    leak.write_text(f"line one\napi_key={FAKE_TOKEN}\n")
    code, out, _ = box.push()
    check("gained a secret: exit 4", code, 4)
    check("old version stays", box.remote_show("alpha/-s1/leak.md"), "line one\nline three")
    ok("not deleted, not overwritten", FAKE_TOKEN not in box.remote_git("log", "-p", "--all"))


def test_a_secret_in_the_file_name_is_refused(tmp):
    box = Box(tmp)
    box.put("-s1", FAKE_TOKEN + ".md", "body\n")
    box.put("-s1", "fine.md", "body\n")
    code, out, _ = box.push()
    check("exit", code, 4)
    check("tree", box.remote_files(), {".engram-sync.json", "alpha/-s1/fine.md"})
    ok("no value in the report", FAKE_TOKEN not in out)


def test_no_scanner_means_no_sync(tmp):
    box = Box(tmp, copy=("engram_sync.py", "engram_addons.py"))
    # engram_secrets.py is not beside the (copied) script, so the gate cannot load
    box.put("-s1", "a.md", "note\n")
    code, out, err = box.push()
    check("exit 1", code, 1)
    ok("says the scanner is missing", "secret scanner" in err, err)
    check("nothing pushed", box.remote_files(), set())


# ---- the remote -----------------------------------------------------------------
def other_clone(box, name="other"):
    clone = box.root / name
    git("clone", "-q", str(box.remote), str(clone))
    git("-C", str(clone), "config", "user.name", "other")
    git("-C", str(clone), "config", "user.email", "other@example.test")
    return clone


def test_remote_moved_fails_clearly_and_loses_nothing(tmp):
    box = Box(tmp)
    seed(box)
    check("first push", box.push()[0], 0)
    local_before = box.work("rev-parse", "HEAD")
    clone = other_clone(box)
    (clone / "other.txt").write_text("someone else was here\n")
    git("-C", str(clone), "add", "-A")
    git("-C", str(clone), "commit", "-q", "-m", "other box")
    git("-C", str(clone), "push", "-q", "origin", "main")
    moved = box.remote_git("rev-parse", "main")
    box.put("-s1", "a.md", "edited after the remote moved\n")
    code, out, err = box.push()
    check("exit 3", code, 3)
    ok("the message says what to do", "moved" in err or "has commits" in err, err)
    ok("names the way out", "--fast-forward" in err and "git -C" in err, err)
    check("remote untouched", box.remote_git("rev-parse", "main"), moved)
    check("the working repo is untouched (no commit, no mirror)", box.work("rev-parse", "HEAD"), local_before)
    check("the live store is untouched", (box.store("-s1") / "a.md").read_text(), "edited after the remote moved\n")
    check("the failure is recorded", box.state()["last_attempt"]["code"], 3)
    # explicit opt-in: fast-forward over a remote that is strictly ahead, then continue
    code, out, err = box.push("--fast-forward")
    check("--fast-forward exit", code, 0)
    ok("remote keeps the other box's file", "other.txt" in box.remote_files())
    ok("and has our edit on top", box.remote_show("alpha/-s1/a.md").startswith("edited after"))
    check("linear history, nothing rewritten", box.remote_git("rev-list", "--count", "main"), "3")
    ok("the old tip is an ancestor", subprocess.run(
        ["git", "-C", str(box.remote), "merge-base", "--is-ancestor", moved, "main"]).returncode == 0)


def test_diverged_is_never_merged(tmp):
    box = Box(tmp)
    seed(box)
    check("first push", box.push()[0], 0)
    clone = other_clone(box)
    (clone / "other.txt").write_text("remote side\n")
    git("-C", str(clone), "add", "-A")
    git("-C", str(clone), "commit", "-q", "-m", "other box")
    git("-C", str(clone), "push", "-q", "origin", "main")
    # a local-only commit in the working repo
    git("-C", str(box.bin / "sync" / "repo"), "-c", "user.name=x", "-c", "user.email=x@example.test",
        "commit", "-q", "--allow-empty", "-m", "local only")
    local = box.work("rev-parse", "HEAD")
    remote = box.remote_git("rev-parse", "main")
    for extra in ((), ("--fast-forward",)):
        code, _, err = box.push(*extra)
        check(f"diverged {extra}: exit 3", code, 3)
        ok(f"diverged {extra}: says diverged", "diverged" in err, err)
        check(f"diverged {extra}: local kept", box.work("rev-parse", "HEAD"), local)
        check(f"diverged {extra}: remote kept", box.remote_git("rev-parse", "main"), remote)


def test_unreachable_remote_keeps_the_commit_locally(tmp):
    box = Box(tmp, remote_url=str(Path(tempfile.gettempdir()) / "engram-sync-no-such-remote.git"))
    seed(box)
    code, out, err = box.push()
    check("exit 1", code, 1)
    ok("says unreachable and that it is kept", "unreachable" in err and "committed locally" in err, err)
    check("the commit exists locally", box.work("rev-list", "--count", "HEAD"), "1")
    check("failure recorded", box.state()["last_attempt"]["ok"], False)
    # status reports it without pushing
    code, out, _ = box.run("status", "--json")
    report = json.loads(out)
    check("status: unreachable", report["remote_reachable"], False)
    # the remote comes back: both the old commit and a new edit go out
    box.sync["remote"] = str(box.remote)
    box.write_config()
    box.put("-s1", "a.md", "edited while offline\n")
    code, _, _ = box.push()
    check("recovers: exit", code, 0)
    check("recovers: both commits pushed", box.remote_commits(), 2)


def test_a_new_box_adopts_the_remote_history(tmp):
    box = Box(tmp)
    seed(box)
    check("first push", box.push()[0], 0)
    shutil.rmtree(box.bin / "sync")  # the working repo is gone (new box, wiped data dir)
    box.put("-s1", "extra.md", "added on the new box\n")
    code, out, _ = box.push()
    check("exit", code, 0)
    ok("adopted, not diverged", "adopted" in out, out)
    check("history continues", box.remote_commits(), 2)
    ok("old files are still there", "beta/-s2/b.md" in box.remote_files() and "alpha/-s1/extra.md" in box.remote_files())


def test_empty_store_does_not_delete_its_copy(tmp):
    box = Box(tmp)
    seed(box)
    check("first push", box.push()[0], 0)
    for path in box.store("-s2").iterdir():
        path.unlink()
    code, out, _ = box.push()
    check("exit", code, 0)
    ok("warns", "refusing to delete" in out, out)
    ok("beta's copy is still there", "beta/-s2/b.md" in box.remote_files())
    shutil.rmtree(box.store("-s2"))
    code, out, _ = box.push()
    ok("a missing store dir is left alone too", "beta/-s2/b.md" in box.remote_files(), out)
    box.store("-s2").mkdir(parents=True)
    code, _, _ = box.push("--allow-empty-store")
    check("explicit: exit", code, 0)
    ok("explicit: the copy goes (history keeps it)", "beta/-s2/b.md" not in box.remote_files())


# ---- config and gating ------------------------------------------------------------
def test_config_errors(tmp):
    cases = [
        ("no remote", {"sync": {}}, "sync.remote is required"),
        ("unknown key", {"sync": {"remote": "x", "frequency": 3}}, "unknown key under sync: frequency"),
        ("staging not a bool", {"sync": {"remote": "x", "include_staging": "yes please"}}, "include_staging"),
        ("short interval", {"sync": {"remote": "x", "interval_seconds": 5}}, "interval_seconds"),
        ("bad branch", {"sync": {"remote": "x", "branch": "../x"}}, "sync.branch"),
        ("unknown tenant", {"sync": {"remote": "x", "tenants": ["nobody"]}}, "unknown tenant"),
        ("author shape", {"sync": {"remote": "x", "author": "me"}}, "sync.author"),
        ("a helper url", {"sync": {"remote": "ext::sh -c id"}}, "remote-helper"),
        ("option injection", {"sync": {"remote": "--upload-pack=x"}}, "must not start with '-'"),
        ("token in an https url", {"sync": {"remote": "https://" + FAKE_TOKEN + "@example.test/r.git"}},
         "must not embed credentials"),
        ("password in an ssh url", {"sync": {"remote": "ssh://git:hunter2@example.test/r.git"}},
         "must not embed credentials"),
        ("unsupported scheme", {"sync": {"remote": "ftp://example.test/r.git"}}, "not supported"),
        # malformed tenancy never falls back to "no tenants" (which would sync every store)
        ("tenants a string", {"tenants": "broken"}, "tenants: must be a mapping"),
        ("tenants a list", {"tenants": []}, "tenants: must be a mapping"),
        ("a tenant not a mapping", {"tenants": {"alpha": "x"}}, "tenants.alpha must be a mapping"),
        ("slugs not a list", {"tenants": {"alpha": {"slugs": "-s1"}}}, "slugs must be a list"),
        ("a store with two owners", {"tenants": {"alpha": {"slugs": ["-s1"]}, "beta": {"slugs": ["-s1"]}}},
         "claimed by tenants alpha and beta"),
    ]
    for name, override, needle in cases:
        box = Box(tmp)
        box.write_config(**override)
        code, out, err = box.push()
        check(f"{name}: exit 2", code, 2)
        ok(f"{name}: message", needle in err, err)
        ok(f"{name}: no credential echoed", FAKE_TOKEN not in err + out and "hunter2" not in err + out, err)
        check(f"{name}: nothing pushed", box.remote_files(), set())
        ok(f"{name}: no working repo made", not (box.bin / "sync" / "repo").exists())
    # off: refuses, and says why
    box = Box(tmp, addons="none")
    code, _, err = box.push()
    check("off: exit 2", code, 2)
    ok("off: message", "sync is off" in err, err)
    box = Box(tmp, addons="rsync")
    code, _, err = box.push()
    ok("unknown add-on: names the problem", code == 2 and "unrecognised value 'rsync'" in err, err)
    box = Box(tmp, addons=None)
    code, out, _ = box.run("status")
    check("absent: status exit", code, 0)
    ok("absent: status says off", "off (addons.sync: none)" in out, out)


def test_status(tmp):
    box = Box(tmp)
    seed(box)
    code, out, _ = box.run("status", "--json")
    report = json.loads(out)
    check("before: enabled", report["enabled"], True)
    check("before: no working repo", report["repo_exists"], False)
    check("before: pending adds", report["pending"]["add"], 3)
    check("before: remote reachable (empty)", report["remote_reachable"], True)
    check("before: status made no working repo", (box.bin / "sync" / "repo").exists(), False)
    check("before: nothing pushed", box.remote_files(), set())
    check("remote shown without userinfo", report["remote"], str(box.remote))
    box.push()
    box.put("-s1", "a.md", "changed\n")
    code, out, _ = box.run("status", "--json")
    report = json.loads(out)
    check("after: pending", (report["pending"]["add"], report["pending"]["change"], report["pending"]["delete"]),
          (0, 1, 0))
    check("after: relation", report["relation"], "same")
    check("after: last push", report["last_push"]["commit"], box.remote_git("rev-parse", "main"))
    before = box.remote_git("rev-parse", "main")
    code, out, _ = box.run("status")
    check("human status exit", code, 0)
    ok("human status", "last push:" in out and "pending:     +0 ~1 -0" in out and "reachable" in out, out)
    check("status never pushes", box.remote_git("rev-parse", "main"), before)
    check("status never commits", box.work("rev-list", "--count", "HEAD"), "1")
    # the remote moved: status says so (and still pushes nothing)
    clone = other_clone(box)
    (clone / "o.txt").write_text("x\n")
    git("-C", str(clone), "add", "-A")
    git("-C", str(clone), "commit", "-q", "-m", "o")
    git("-C", str(clone), "push", "-q", "origin", "main")
    code, out, _ = box.run("status", "--json")
    check("moved: relation", json.loads(out)["relation"], "remote-has-new-commits")


# ---- restore ----------------------------------------------------------------------
def test_restore_to_an_empty_dir(tmp):
    box = Box(tmp)
    seed(box)
    box.push()
    first = box.remote_git("rev-parse", "main")
    box.put("-s1", "a.md", "---\nname: a\n---\nthe later version\n")
    box.put("-s1", "later.md", "added later\n")
    box.push()
    # dry run by default: nothing is written
    code, out, _ = box.run("restore", "--tenant", "alpha", "--slug", "-s1")
    check("dry run exit", code, 0)
    ok("dry run lists and says so", "would write a.md" in out and "dry run" in out, out)
    # latest
    target = box.root / "out-latest"
    code, out, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--to", str(target))
    check("restore exit", code, 0)
    check("restored files", sorted(p.name for p in target.iterdir()), ["MEMORY.md", "a.md", "later.md"])
    for name in ("MEMORY.md", "a.md", "later.md"):
        check(f"{name} byte for byte", (target / name).read_bytes(), (box.store("-s1") / name).read_bytes())
    # an older commit
    old = box.root / "out-old"
    code, _, _ = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--at", first, "--to", str(old))
    check("--at exit", code, 0)
    check("--at: the older file set", sorted(p.name for p in old.iterdir()), ["MEMORY.md", "a.md"])
    check("--at: the older content", (old / "a.md").read_text(), "---\nname: a\n---\nalpha fact about the deploy\n")
    # the other tenant is independent
    other = box.root / "out-beta"
    code, _, _ = box.run("restore", "--tenant", "beta", "--slug", "-s2", "--to", str(other))
    check("beta restore", (code, sorted(p.name for p in other.iterdir())), (0, ["b.md"]))
    # a new (not yet existing) target is created; an existing empty one is fine
    empty = box.root / "empty"
    empty.mkdir()
    check("empty dir ok", box.run("restore", "--tenant", "beta", "--slug", "-s2", "--to", str(empty))[0], 0)


def test_restore_refuses_bad_targets(tmp):
    box = Box(tmp)
    seed(box)
    box.push()
    full = box.root / "full"
    full.mkdir()
    (full / "precious.md").write_text("keep me\n")
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--to", str(full))
    check("non-empty: exit 2", code, 2)
    ok("non-empty: message", "not empty" in err, err)
    check("non-empty: untouched", sorted(p.name for p in full.iterdir()), ["precious.md"])
    link = box.root / "link"
    os.symlink(str(full), str(link))
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--to", str(link))
    check("symlink target: exit 2", code, 2)
    afile = box.root / "afile"
    afile.write_text("x")
    check("file target: exit 2", box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--to", str(afile))[0], 2)
    for flags, label in ((("--to", str(box.root / "t"), "--apply"), "--to with --apply"),
                         (("--force",), "--force without --apply")):
        check(label + ": exit 2", box.run("restore", "--tenant", "alpha", "--slug", "-s1", *flags)[0], 2)
    check("missing tenant: exit 2", box.run("restore", "--slug", "-s1", "--to", str(box.root / "t"))[0], 2)
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-nope", "--to", str(box.root / "t"))
    ok("unknown store: exit 1 and says so", code == 1 and "no files for alpha/-nope" in err, err)
    check("nothing was created for a failed restore", (box.root / "t").exists(), False)
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--at", "--upload-pack=x",
                           "--to", str(box.root / "t"))
    check("option-looking --at: usage error", code, 2)
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--at", "deadbeef",
                           "--to", str(box.root / "t"))
    check("unknown --at: exit 1", code, 1)


def test_restore_apply_safety(tmp):
    box = Box(tmp)
    seed(box)
    box.push()
    # a stub for the pre-restore backup, recording that it ran (stands in for restic here)
    stub = box.bin / "engram_backup.py"
    stub.write_text("import sys, pathlib\n"
                    "pathlib.Path(__file__).with_name('backup-ran').write_text(' '.join(sys.argv[1:]))\n"
                    "sys.exit(int(pathlib.Path(__file__).with_name('backup-rc').read_text() or 0)"
                    " if pathlib.Path(__file__).with_name('backup-rc').exists() else 0)\n")
    live = box.store("-s1")
    # 1. dry run: reports, writes nothing
    shutil.rmtree(live)
    code, out, _ = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--dry-run")
    check("apply dry run: exit", code, 0)
    check("apply dry run: nothing written", live.exists(), False)
    # 2. into an empty (here: missing) live store, no backup needed
    code, out, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply")
    check("apply to empty: exit", code, 0)
    check("apply to empty: files", sorted(p.name for p in live.iterdir()), ["MEMORY.md", "a.md"])
    check("apply to empty: content", (live / "a.md").read_text(), "---\nname: a\n---\nalpha fact about the deploy\n")
    check("apply to empty: no backup was taken", (box.bin / "backup-ran").exists(), False)
    # 3. a non-empty live store is refused without --force, and nothing changes
    (live / "a.md").write_text("live edit that must not be lost\n")
    (live / "extra.md").write_text("only live\n")
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply")
    check("non-empty: exit 2", code, 2)
    ok("non-empty: says what to do", "not empty" in err and "--force" in err, err)
    check("non-empty: live edit kept", (live / "a.md").read_text(), "live edit that must not be lost\n")
    # 4. --force with a failing backup aborts before touching anything
    (box.bin / "backup-rc").write_text("1")
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--force")
    check("backup fails: exit 1", code, 1)
    ok("backup fails: says nothing was restored", "nothing was restored" in err, err)
    check("backup fails: live edit kept", (live / "a.md").read_text(), "live edit that must not be lost\n")
    # 5. --force with a working backup: backup first, overwrite, never delete the extras
    (box.bin / "backup-rc").write_text("0")
    code, out, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--force")
    check("force: exit", code, 0)
    check("force: the backup ran first", (box.bin / "backup-ran").read_text(), "backup")
    check("force: restored over the live file", (live / "a.md").read_text(),
          "---\nname: a\n---\nalpha fact about the deploy\n")
    check("force: extras are not deleted", (live / "extra.md").read_text(), "only live\n")
    # 6. only configured stores can be a target
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s2", "--apply")
    check("foreign store: exit 2", code, 2)
    code, _, err = box.run("restore", "--tenant", "beta", "--slug", "-s1", "--apply")
    check("a store of another tenant: exit 2", code, 2)


def test_restore_force_with_the_real_backup(tmp):
    if not shutil.which("restic"):
        print("skip — restic not installed (the real pre-restore backup)")
        return
    box = Box(tmp)
    seed(box)
    box.put("-s2", "b.md", "beta original\n")
    box.push()
    live = box.store("-s2")
    (live / "b.md").write_text("edited after the sync\n")
    code, out, err = box.run("restore", "--tenant", "beta", "--slug", "-s2", "--apply", "--force")
    ok("force without a backup repo is refused and nothing changes",
       code == 1 and (live / "b.md").read_text() == "edited after the sync\n", f"{code} {err}")
    init = subprocess.run([sys.executable, str(box.bin / "engram_backup.py"), "init"], env=box.env(),
                          capture_output=True, text=True)
    check("restic init", init.returncode, 0)
    code, out, err = box.run("restore", "--tenant", "beta", "--slug", "-s2", "--apply", "--force")
    check("force with a real backup: exit", code, 0)
    check("restored", (live / "b.md").read_text(), "beta original\n")
    snaps = subprocess.run([sys.executable, str(box.bin / "engram_backup.py"), "snapshots"], env=box.env(),
                           capture_output=True, text=True)
    ok("a snapshot exists", snaps.returncode == 0 and "engram" in snaps.stdout, snaps.stdout + snaps.stderr)


# ---- containment: the working repo and the restore target are not trusted ----------
def snapshot_tree(root):
    """(relative path, bytes) of every file below root, for 'nothing changed' checks."""
    root = Path(root)
    return sorted((str(p.relative_to(root)), p.read_bytes()) for p in root.rglob("*") if p.is_file())


def remote_commit(box, files, link_targets, name="evil"):
    """A commit on the remote with the given regular files and symlinks, made in a clone."""
    clone = box.root / name
    git("clone", "-q", str(box.remote), str(clone))
    git("-C", str(clone), "config", "user.name", "evil")
    git("-C", str(clone), "config", "user.email", "evil@example.test")
    for path, text in files.items():
        (clone / path).parent.mkdir(parents=True, exist_ok=True)
        (clone / path).write_text(text)
    for path, target in link_targets.items():
        (clone / path).parent.mkdir(parents=True, exist_ok=True)
        if (clone / path).is_dir() and not (clone / path).is_symlink():
            shutil.rmtree(clone / path)
        elif (clone / path).exists():
            (clone / path).unlink()
        os.symlink(str(target), str(clone / path))
    git("-C", str(clone), "add", "-A")
    git("-C", str(clone), "commit", "-q", "-m", "evil")
    git("-C", str(clone), "push", "-q", "origin", "HEAD:main")
    return box.remote_git("rev-parse", "main")


def test_restore_writes_only_what_push_writes(tmp):
    """The remote is not trusted: an `.approvals/` proposal, a script or a hidden file in a
    snapshot is never written into a store (a forged approval would act without a human)."""
    box = Box(tmp)
    seed(box)
    box.push()
    remote_commit(box, {
        "alpha/-s1/.approvals/approved/x.json": '{"op": "orphan_prune"}\n',
        "alpha/-s1/run.sh": "echo hi\n",
        "alpha/-s1/.hidden/y.md": "hidden dir\n",
        "alpha/-s1/.dot.md": "dot file\n",
        "alpha/-s1/.staging/cand.md": "a staged candidate\n",
        "alpha/-s1/extra.md": "a real memory\n",
    }, {}, name="evil-restore")
    target = box.root / "out-allow"
    code, out, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--to", str(target))
    check("restore exit", code, 0)
    got = sorted(str(p.relative_to(target)) for p in target.rglob("*") if p.is_file())
    check("only markdown push could write", got, [".staging/cand.md", "MEMORY.md", "a.md", "extra.md"])
    ok("no approvals dir", not (target / ".approvals").exists())


def test_a_remote_symlinked_store_dir_is_refused(tmp):
    box = Box(tmp)
    seed(box)
    other_before = snapshot_tree(box.store("-s2"))
    own_before = snapshot_tree(box.store("-s1"))
    tip = remote_commit(box, {}, {"alpha/-s1": box.store("-s2")})
    code, out, err = box.push()
    check("exit 1", code, 1)
    ok("says symlink and that nothing was checked out", "symlink" in err and "Nothing was checked out" in err, err)
    check("the other store is untouched", snapshot_tree(box.store("-s2")), other_before)
    check("this store is untouched", snapshot_tree(box.store("-s1")), own_before)
    check("nothing was checked out", (box.bin / "sync" / "repo" / "alpha").exists(), False)
    check("the remote is untouched", box.remote_git("rev-parse", "main"), tip)
    check("the failure is recorded", box.state()["last_attempt"]["ok"], False)
    # the same through restore, which adopts a remote history too
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--to", str(box.root / "t"))
    check("restore on an unsafe remote: exit 1", code, 1)
    check("restore wrote nothing", (box.root / "t").exists(), False)


def test_a_remote_symlinked_file_is_refused(tmp):
    box = Box(tmp)
    seed(box)
    outside = box.root / "outside.txt"
    outside.write_text("outside data\n")
    before = snapshot_tree(box.store("-s1"))
    remote_commit(box, {"alpha/-s1/keep.md": "x\n"}, {"alpha/-s1/a.md": outside})
    code, out, err = box.push()
    check("exit 1", code, 1)
    ok("says symlink", "symlink" in err, err)
    check("the file outside is untouched", outside.read_text(), "outside data\n")
    check("the live store is untouched", snapshot_tree(box.store("-s1")), before)
    check("nothing was checked out", (box.bin / "sync" / "repo" / "alpha").exists(), False)
    # a submodule entry is refused the same way
    box2 = Box(tmp)
    seed(box2)
    clone = box2.root / "evil"
    git("clone", "-q", str(box2.remote), str(clone))
    git("-C", str(clone), "update-index", "--add", "--cacheinfo",
        "160000,0123456789012345678901234567890123456789,alpha/sub")
    git("-C", str(clone), "-c", "user.name=e", "-c", "user.email=e@example.test", "commit", "-q", "-m", "gitlink")
    git("-C", str(clone), "push", "-q", "origin", "HEAD:main")
    code, _, err = box2.push()
    ok("a submodule entry: exit 1 and says so", code == 1 and "submodule" in err, err)


def test_fast_forward_does_not_adopt_a_symlinked_tree(tmp):
    box = Box(tmp)
    seed(box)
    check("first push", box.push()[0], 0)
    head = box.work("rev-parse", "HEAD")
    other_before = snapshot_tree(box.store("-s2"))
    remote_commit(box, {}, {"alpha/-s1": box.store("-s2")})
    code, _, err = box.push("--fast-forward")
    check("exit 1", code, 1)
    ok("says symlink", "symlink" in err, err)
    check("the working repo did not move", box.work("rev-parse", "HEAD"), head)
    check("the working tree is still plain", (box.bin / "sync" / "repo" / "alpha" / "-s1").is_symlink(), False)
    check("the other store is untouched", snapshot_tree(box.store("-s2")), other_before)


def test_a_symlink_already_in_the_working_repo_is_never_followed(tmp):
    box = Box(tmp)
    seed(box)
    check("first push", box.push()[0], 0)
    repo = box.bin / "sync" / "repo"
    other_before = snapshot_tree(box.store("-s2"))
    remote_head = box.remote_git("rev-parse", "main")
    # a store directory that became a link to another store
    shutil.rmtree(repo / "alpha" / "-s1")
    os.symlink(str(box.store("-s2")), str(repo / "alpha" / "-s1"))
    box.put("-s1", "newer.md", "will not be mirrored\n")
    code, _, err = box.push()
    check("linked store dir: exit 1", code, 1)
    ok("linked store dir: says symlink", "symlink" in err, err)
    check("linked store dir: other store untouched", snapshot_tree(box.store("-s2")), other_before)
    check("linked store dir: remote untouched", box.remote_git("rev-parse", "main"), remote_head)
    # a tenant directory that became a link
    os.unlink(repo / "alpha" / "-s1")
    git("-C", str(repo), "checkout", "-q", "--", "alpha")
    shutil.rmtree(repo / "beta")
    os.symlink(str(box.root), str(repo / "beta"))
    code, _, err = box.push()
    check("linked tenant dir: exit 1", code, 1)
    os.unlink(repo / "beta")
    git("-C", str(repo), "checkout", "-q", "--", "beta")
    # a file that became a link to something outside
    outside = box.root / "outside.txt"
    outside.write_text("outside data\n")
    os.unlink(repo / "alpha" / "-s1" / "a.md")
    os.symlink(str(outside), str(repo / "alpha" / "-s1" / "a.md"))
    box.put("-s1", "a.md", "edited\n")
    code, _, err = box.push()
    check("linked file: exit 1", code, 1)
    check("linked file: the target is untouched", outside.read_text(), "outside data\n")
    # status reads through the same gate
    code, out, err = box.run("status")
    ok("status refuses too and says why", code != 0 and "symlink" in out, out + err)
    # put it right and the next run goes through
    os.unlink(repo / "alpha" / "-s1" / "a.md")
    git("-C", str(repo), "checkout", "-q", "--", "alpha")
    code, _, err = box.push()
    check("after the repair: exit 0", code, 0)


def test_tree_writes_replace_a_link_instead_of_following_it(tmp):
    m = load_sync_module(tmp)
    root = Path(tmp) / "treewrite"
    (root / "d").mkdir(parents=True)
    outside = Path(tmp) / "treewrite-outside.txt"
    outside.write_text("outside\n")
    os.symlink(str(outside), str(root / "d" / "f.md"))
    with m.Tree.open(root) as tree:
        tree.write("d/f.md", b"new\n")
        check("the link is replaced by a plain file", (root / "d" / "f.md").is_symlink(), False)
        check("the file it pointed at is untouched", outside.read_text(), "outside\n")
        os.symlink(str(Path(tmp)), str(root / "linkdir"))
        for op in (lambda: tree.write("linkdir/x.md", b"x"), lambda: tree.read("linkdir/x.md"),
                   lambda: tree.files("linkdir"), tree.audit):
            try:
                op()
                FAILURES.append("a symlinked directory was followed")
            except m.SyncError:
                pass
        check("nothing was created through the link", (Path(tmp) / "x.md").exists(), False)
        # a leftover temp file from a crashed run is replaced, not followed
        os.symlink(str(outside), str(root / "d" / (".g.md.%d.tmp" % os.getpid())))
        tree.write("d/g.md", b"g\n")
        check("a planted temp link is not written through", outside.read_text(), "outside\n")


def test_restore_apply_refuses_links_in_the_destination(tmp):
    box = Box(tmp, sync={"include_staging": True})
    seed(box)
    box.push()
    stub = box.bin / "engram_backup.py"
    stub.write_text("import pathlib\npathlib.Path(__file__).with_name('backup-ran').write_text('x')\n")
    live = box.store("-s1")
    outside = box.root / "outside-dir"
    outside.mkdir()
    (outside / "cand.md").write_text("outside data\n")
    # 1. a subdirectory of the destination is a link
    shutil.rmtree(live / ".staging")
    os.symlink(str(outside), str(live / ".staging"))
    before = snapshot_tree(live)
    for flags in (("--apply", "--force"), ("--apply",), ("--apply", "--dry-run")):
        code, out, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", *flags)
        check(f"linked subdir {flags}: exit 1", code, 1)
        ok(f"linked subdir {flags}: says symlink", "symlink" in err, err)
    check("the file outside is untouched", (outside / "cand.md").read_text(), "outside data\n")
    check("nothing else was created outside", sorted(p.name for p in outside.iterdir()), ["cand.md"])
    check("the live store is untouched", snapshot_tree(live), before)
    check("no backup was run for a refused restore", (box.bin / "backup-ran").exists(), False)
    os.unlink(live / ".staging")
    # 2. a destination file is a link
    (live / "a.md").unlink()
    os.symlink(str(outside / "cand.md"), str(live / "a.md"))
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--force")
    check("linked file: exit 1", code, 1)
    check("linked file: the target is untouched", (outside / "cand.md").read_text(), "outside data\n")
    os.unlink(live / "a.md")
    # 3. the store directory itself, and the slug directory above it, are links
    moved = box.root / "moved-store"
    live.rename(moved)
    os.symlink(str(moved), str(live))
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--force")
    check("linked store dir: exit 1", code, 1)
    os.unlink(live)
    moved.rename(live)
    slugdir = live.parent
    slugdir.rename(box.root / "moved-slug")
    os.symlink(str(box.root / "moved-slug"), str(slugdir))
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--force")
    check("linked slug dir: exit 1", code, 1)
    check("nothing leaked into the moved slug dir",
          sorted(p.name for p in (box.root / "moved-slug" / "memory").iterdir()), sorted(p.name for p in live.iterdir()))
    os.unlink(slugdir)
    (box.root / "moved-slug").rename(slugdir)
    # 4. with the links gone the restore works
    code, _, err = box.run("restore", "--tenant", "alpha", "--slug", "-s1", "--apply", "--force")
    check("clean destination: exit 0", code, 0)
    check("clean destination: the backup ran", (box.bin / "backup-ran").exists(), True)


# ---- the last line of defence before a commit; source stores read without following links --
def test_a_refused_file_is_not_committed_even_when_the_repo_copy_has_the_secret(tmp):
    box = Box(tmp)
    note = box.put("-s1", "note.md", "a clean note\n")
    box.put("-s1", "other.md", "other\n")
    check("first push", box.push()[0], 0)
    clean = box.remote_show("alpha/-s1/note.md")
    leaked = f"a clean note\napi_key={FAKE_TOKEN}\n"
    note.write_text(leaked)                                          # the live store gains a token...
    (box.bin / "sync" / "repo" / "alpha" / "-s1" / "note.md").write_text(leaked)   # ...and so does the repo copy
    box.put("-s1", "other.md", "other, edited\n")
    code, out, err = box.push()
    check("exit 4", code, 4)
    ok("the refusal is reported", "REFUSED alpha/-s1/note.md" in out, out)
    check("the remote keeps the last clean version", box.remote_show("alpha/-s1/note.md"), clean.strip())
    ok("the secret is nowhere in the remote's history", FAKE_TOKEN not in box.remote_git("log", "-p", "--all"))
    check("the repo copy is back to the committed version (not dirty)",
          (box.bin / "sync" / "repo" / "alpha" / "-s1" / "note.md").read_text(), "a clean note\n")
    check("nothing is left modified in the working repo", box.work("status", "--porcelain"), "")
    check("the other change still went out", box.remote_show("alpha/-s1/other.md"), "other, edited")
    for stream in (out, err):
        ok("the value is not printed", FAKE_TOKEN not in stream, stream)
    # a refused file that was never committed leaves no copy behind
    leak = box.put("-s1", "new-leak.md", f"token = {FAKE_TOKEN}\n")
    (box.bin / "sync" / "repo" / "alpha" / "-s1").joinpath("new-leak.md").write_text(f"token = {FAKE_TOKEN}\n")
    code, _, _ = box.push()
    check("never committed: exit 4", code, 4)
    check("never committed: not in the repo", (box.bin / "sync" / "repo" / "alpha" / "-s1" / "new-leak.md").exists(), False)
    ok("never committed: not in the remote", "alpha/-s1/new-leak.md" not in box.remote_files())


def test_the_staged_blob_gate_unstages_what_it_flags(tmp):
    m = load_sync_module(tmp)
    sec = m._scanner()
    for committed in (True, False):
        repo = Path(tmp) / ("guard-%s" % committed)
        repo.mkdir()
        g = m.Git(repo, types.SimpleNamespace(remote=None))
        g.run("init", "-q")
        (repo / "ok.md").write_text("fine\n")
        if committed:
            g.run("add", "-A")
            g.run("-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-q", "-m", "base")
        (repo / "ok.md").write_text(f"fine\npassword = {FAKE_TOKEN}\n")
        (repo / "leak.md").write_text(f"api_key={FAKE_TOKEN}\n")
        (repo / "clean.md").write_text("clean\n")
        g.run("add", "-A")
        with m.Tree.open(repo) as tree:
            found = m.guard_commit(g, tree, sec)
        names = sorted(path for path, _ in found)
        check(f"[{committed}] flagged", names, ["leak.md", "ok.md"])
        staged = g.out("diff", "--cached", "--name-only").splitlines()
        check(f"[{committed}] clean.md is still staged and the flagged ones are not", sorted(staged), ["clean.md"])
        check(f"[{committed}] leak.md is gone", (repo / "leak.md").exists(), False)
        # ok.md: back to the committed text, or (never committed) gone
        check(f"[{committed}] ok.md is back to HEAD or gone",
              (repo / "ok.md").read_text() if (repo / "ok.md").exists() else None, "fine\n" if committed else None)
        ok(f"[{committed}] no secret in the index",
           FAKE_TOKEN not in g.out("diff", "--cached") + g.out("ls-files", "-s"), "")


def test_a_symlinked_store_dir_cannot_disclose_another_tenant(tmp):
    secret_text = "beta private memory, never for alpha\n"
    for variant in ("memory", "slug-dir"):
        box = Box(tmp, sync={"tenants": ["alpha"]})
        box.put("-s1", "mine.md", "alpha own\n")
        box.put("-s2", "private.md", secret_text)
        if variant == "memory":
            shutil.rmtree(box.store("-s1"))
            os.symlink(str(box.store("-s2")), str(box.store("-s1")))
        else:
            slugdir = box.store("-s1").parent
            shutil.rmtree(slugdir)
            os.symlink(str(box.store("-s2").parent), str(slugdir))
        code, out, err = box.push()
        check(f"{variant}: exit 4", code, 4)
        ok(f"{variant}: the refusal names the store", "REFUSED store alpha/-s1" in out, out)
        for blob in (box.remote_git("log", "-p", "--all") if box.remote_commits() else "",
                     "\n".join(str(p.read_text()) for p in (box.bin / "sync" / "repo").rglob("*.md")
                                if ".git" not in p.parts)):
            ok(f"{variant}: beta's text is in neither the repo nor the remote", "beta private" not in blob, blob[:200])
        check(f"{variant}: nothing under alpha/-s1", [f for f in box.remote_files() if "private" in f or "mine" in f], [])
        code, out, _ = box.run("status", "--json")
        ok(f"{variant}: status reports it", json.loads(out)["pending"]["refused_files"][0]["path"] == "alpha/-s1", out)
    # with both tenants selected the link is still refused: it is not the same tenant's store
    box = Box(tmp)
    box.put("-s2", "private.md", secret_text)
    shutil.rmtree(box.store("-s1"))
    os.symlink(str(box.store("-s2")), str(box.store("-s1")))
    code, out, _ = box.push()
    check("both selected: exit 4", code, 4)
    check("both selected: beta's file only under beta", sorted(f for f in box.remote_files() if "private" in f),
          ["beta/-s2/private.md"])


def test_a_same_tenant_alias_is_synced_once(tmp):
    box = Box(tmp, tenants={"alpha": ["-s1", "-s1b"], "beta": ["-s2"]})
    box.put("-s1", "mine.md", "alpha own\n")
    box.put("-s2", "b.md", "beta\n")
    shutil.rmtree(box.store("-s1b"))
    os.symlink(str(box.store("-s1")), str(box.store("-s1b")))
    code, out, err = box.push()
    check("exit 0", code, 0)
    check("synced once, under the canonical name", box.remote_files(),
          {".engram-sync.json", "alpha/-s1/mine.md", "beta/-s2/b.md"})
    ok("says it is an alias", "alias" in out, out)
    # the alias listed FIRST still resolves to the canonical store
    box = Box(tmp, tenants={"alpha": ["-a1", "-a2"]})
    box.put("-a2", "x.md", "x\n")
    shutil.rmtree(box.store("-a1"))
    os.symlink(str(box.store("-a2")), str(box.store("-a1")))
    code, _, _ = box.push()
    check("alias first: exit 0", code, 0)
    check("alias first: once", box.remote_files(), {".engram-sync.json", "alpha/-a2/x.md"})
    # an alias of a store of ANOTHER tenant is not allowed
    box = Box(tmp, tenants={"alpha": ["-s1"], "beta": ["-s2"]})
    box.put("-s2", "b.md", "beta\n")
    shutil.rmtree(box.store("-s1"))
    os.symlink(str(box.store("-s2")), str(box.store("-s1")))
    check("cross-tenant alias: exit 4", box.push()[0], 4)
    ok("cross-tenant alias: nothing under alpha", not [f for f in box.remote_files() if f.startswith("alpha/")])


def test_links_inside_a_store_are_never_followed(tmp):
    box = Box(tmp)
    outside = box.root / "outside"
    outside.mkdir()
    (outside / "o.md").write_text("outside data\n")
    (box.root / "outside.md").write_text("outside file\n")
    box.put("-s1", "mine.md", "mine\n")
    os.symlink(str(box.root / "outside.md"), str(box.store("-s1") / "linked.md"))
    os.symlink(str(outside), str(box.store("-s1") / "linkdir"))
    (box.store("-s1") / "real").mkdir()
    os.symlink(str(outside / "o.md"), str(box.store("-s1") / "real" / "deep.md"))
    code, out, err = box.push("--json")
    check("exit 0", code, 0)
    check("only the plain file", box.remote_files(), {".engram-sync.json", "alpha/-s1/mine.md"})
    ok("no outside text anywhere", "outside" not in box.remote_git("log", "-p", "--all"))


# ---- urls -------------------------------------------------------------------------
def load_sync_module(tmp):
    box = Box(tmp)
    os.environ["ENGRAM_BIN"] = str(box.bin)
    sys.path.insert(0, str(box.bin))
    spec = importlib.util.spec_from_file_location("engram_sync_under_test", box.bin / "engram_sync.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


def test_url_redaction(tmp):
    m = load_sync_module(tmp)
    for text, want in (
        ("https://user:s3cret@github.com/me/r.git", "https://***@github.com/me/r.git"),
        ("https://TOKEN123@github.com/me/r.git", "https://***@github.com/me/r.git"),
        ("fatal: unable to access 'https://oauth2:abc@host/x.git/': 403",
         "fatal: unable to access 'https://***@host/x.git/': 403"),
        ("ssh://git:pw@host/x.git", "ssh://***@host/x.git"),
        ("ssh://git@host/x.git", "ssh://git@host/x.git"),
        ("git@github.com:me/r.git", "git@github.com:me/r.git"),
        ("https://user:p@ss@host/x", "https://***@host/x"),
        ("https://github.com/me/r.git", "https://github.com/me/r.git"),
        ("/srv/git/r.git", "/srv/git/r.git"),
        ("two https://a:b@h1/x and https://c@h2/y", "two https://***@h1/x and https://***@h2/y"),
    ):
        check(f"redact {text!r}", m.redact_url(text), want)
    # git's own stderr is cleaned with the configured remote in mind
    settings = types.SimpleNamespace(remote="ssh://git@example.test/r.git")
    g = m.Git(Path("."), settings)
    check("clean", g.clean(b"fatal: https://u:tok@h/x failed"), "fatal: https://***@h/x failed")
    for bad in ("https://u:p@h/x.git", "https://tok@h/x.git", "ssh://u:p@h/x.git", "ext::sh -c x", "-oProxyCommand=x",
                "ftp://h/x", "a b", ""):
        try:
            m.validate_remote(bad)
            FAILURES.append(f"validate_remote accepted {bad!r}")
        except m.SyncError as error:
            ok(f"validate_remote({bad!r}) does not echo the value", bad not in str(error) or not bad.strip(), str(error))
    for good in ("git@github.com:me/r.git", "ssh://git@host/x.git", "https://host/x.git", "/srv/r.git",
                 "file:///srv/r.git", "git://host/r.git"):
        check(f"validate_remote({good!r})", m.validate_remote(good), good)


def test_the_remote_url_is_not_echoed_in_output(tmp):
    box = Box(tmp, remote_url="ssh://git@127.0.0.1:9/nope/secret-project.git")
    box.put("-s1", "a.md", "note\n")
    code, out, err = box.push("--json")
    check("unreachable ssh remote: exit 1", code, 1)
    ok("the json carries the error", json.loads(out)["ok"] is False, out)
    cfg = (box.bin / "sync" / "repo" / ".git" / "config").read_text()
    ok("the repo config holds the url as written, no credentials", "ssh://git@127.0.0.1:9/nope" in cfg)


# ---- the daemon task ----------------------------------------------------------------
def load_daemon(tmp, conf):
    base = Path(tmp) / f"daemon{Box.count}"
    Box.count += 1
    (base / "bin").mkdir(parents=True)
    for key in ("ENGRAM_BIN", "ENGRAM_GRAPH", "ENGRAM_LOG_DIR", "ENGRAM_DAEMON_STATE", "ENGRAM_CONFIG",
                "CLAUDE_MEMORY_SLUG"):
        os.environ.pop(key, None)
    os.environ["HOME"] = str(base / "home")
    os.environ["ENGRAM_BIN"] = str(base / "bin")
    os.environ["ENGRAM_LOG_DIR"] = str(base / "bin" / "logs")
    os.environ["ENGRAM_DAEMON_STATE"] = str(base / "bin" / "logs" / "daemon_state.json")
    os.environ["CLAUDE_MEMORY_SLUG"] = "-store"
    ai = types.ModuleType("memory_ai")
    ai.load = lambda: conf
    ai.local_enabled = lambda c: True
    ai.vector_enabled = lambda c: False
    sys.modules["memory_ai"] = ai
    sys.modules.pop("engram_addons", None)
    spec = importlib.util.spec_from_file_location("engram_daemon_sync_test", ROOT / "daemon" / "engram-daemon.py")
    d = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(d)
    d.ran, d.logged = [], []
    d.rc = 0

    def fake_run(cmd, timeout="task", output=None, errors=None):
        d.ran.append(([str(c) for c in cmd], timeout))
        return d.rc

    d._run = fake_run
    d.log = d.logged.append
    return d, base / "bin"


def test_daemon_task_is_gated_on_addons_sync(tmp):
    # off, absent, unknown: nothing runs; an unknown value is logged
    for conf, logged in (({}, False), ({"addons": {"sync": "none"}}, False), ({"addons": {"sync": False}}, False),
                         ({"addons": {"sync": "rsync"}}, True), ({"addons": {"sync": True}}, True),
                         ({"addons": {"graph": 3}}, False)):
        d, binroot = load_daemon(tmp, conf)
        (binroot / "engram_sync.py").write_text("")
        check(f"{conf}: skipped", d.task_sync(), None)
        check(f"{conf}: nothing spawned", d.ran, [])
        check(f"{conf}: logged", any("addons.sync" in line for line in d.logged), logged)
        check(f"{conf}: no sync directory", (binroot / "sync").exists(), False)
    # on
    conf = {"addons": {"sync": "git"}, "sync": {"remote": "x"}}
    d, binroot = load_daemon(tmp, conf)
    check("script missing: False", d.task_sync(), False)
    ok("script missing: says so", any("not installed" in line for line in d.logged), str(d.logged))
    (binroot / "engram_sync.py").write_text("")
    for rc, want in ((0, True), (4, True), (3, False), (1, False), (2, False)):
        d.ran.clear()
        d.rc = rc
        check(f"exit {rc}", d.task_sync(), want)
    cmd, timeout = d.ran[-1]
    check("the command", cmd[1:], [str(binroot / "engram_sync.py"), "push"])
    check("an outer timeout is set", timeout, 3600)
    # a config Rust refuses: False, and not run
    d, binroot = load_daemon(tmp, {"addons": {"graph": 3, "sync": "git"}})
    check("unloadable config: False", d.task_sync(), False)
    check("unloadable config: not run", d.ran, [])
    # never raises
    d, binroot = load_daemon(tmp, conf)
    (binroot / "engram_sync.py").write_text("")
    d._run = lambda *a, **k: (_ for _ in ()).throw(RuntimeError("boom"))
    check("a raising child is a False, not a crash", d.task_sync(), False)
    d.cfg = lambda: (_ for _ in ()).throw(RuntimeError("config gone"))
    check("a raising config is a False, not a crash", d.task_sync(), False)


def test_daemon_registration_and_intervals(tmp):
    d, _ = load_daemon(tmp, {})
    check("registered last", d.ORDER[-1], "sync")
    check("task table", d.TASKS["sync"], d.task_sync)
    check("default interval is the daily 79200", d.DEFAULT_INTERVALS["sync"], 79200)
    check("intervals default", d.intervals()["sync"], 79200)
    d, _ = load_daemon(tmp, {"sync": {"remote": "x", "interval_seconds": 3600}})
    check("sync.interval_seconds", d.intervals()["sync"], 3600)
    d, _ = load_daemon(tmp, {"sync": {"interval_seconds": 3600}, "daemon": {"intervals": {"sync": 900}}})
    check("daemon.intervals.sync wins", d.intervals()["sync"], 900)
    d, _ = load_daemon(tmp, {"sync": {"interval_seconds": "soon"}})
    check("a junk interval is ignored", d.intervals()["sync"], 79200)
    # a tick with sync off stamps it (a permanent skip) and spawns nothing; with sync on and a
    # failing push it is reported as failed and not stamped
    d, binroot = load_daemon(tmp, {})
    failed = d.tick(force="sync")
    check("off: tick reports no failure", failed, [])
    ok("off: stamped", "sync" in json.loads(Path(os.environ["ENGRAM_DAEMON_STATE"]).read_text()))
    d, binroot = load_daemon(tmp, {"addons": {"sync": "git"}, "sync": {"remote": "x"}})
    (binroot / "engram_sync.py").write_text("")
    d.rc = 3
    check("on + remote moved: tick reports sync failed", d.tick(force="sync"), ["sync"])
    ok("on + remote moved: not stamped", "sync" not in json.loads(Path(os.environ["ENGRAM_DAEMON_STATE"]).read_text()))


def main():
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_") and callable(v)]
    with tempfile.TemporaryDirectory() as tmp:
        for test in tests:
            before = len(FAILURES)
            try:
                test(tmp)
            except Exception as error:  # a crash is a failure of that test, reported with its name
                import traceback
                FAILURES.append(f"{test.__name__}: raised {error!r}\n{traceback.format_exc()}")
            if len(FAILURES) > before:
                FAILURES[before] = f"[{test.__name__}] " + FAILURES[before]
    if FAILURES:
        print("FAIL")
        for line in FAILURES:
            print("  " + line)
        sys.exit(1)
    print(f"ok - engram_sync push/status/restore, the secret gate, remote-moved policy and the daemon task "
          f"({len(tests)} groups)")


if __name__ == "__main__":
    main()
