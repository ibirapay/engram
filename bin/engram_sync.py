#!/usr/bin/env python3
"""engram_sync.py: an off-box, versioned copy of the memory stores in a git remote.

The `.md` memory stores are engram's source of truth; the graph and the vector index
are derived from them. This keeps a history of the stores in a git repository you own
(a private repo on any git host, or a bare repo on another machine) and can put one
store back from that history. It is the `sync/git` add-on, run by the daemon's `sync`
task when `addons.sync: git`. Everything is off by default.

    push     mirror the owned stores into a local working repo, refuse files the secret
             scanner flags, commit when something changed, push (never forced)
    status   last push, pending changes, remote reachability (nothing is pushed)
    restore  write one store's files from a commit into an EMPTY directory (--to), or
             put them back in the live store (--apply)

Layout of the working repo (`<engram dir>/sync/repo`, or $ENGRAM_SYNC_DIR/repo):

    .engram-sync.json                 {"layout": 1}
    <tenant>/<slug>/<file>.md         one directory per owned store; `_untenanted` stands
    <tenant>/<slug>/.staging/<f>.md   in for the tenant name on an install without tenants
                                      (.staging only with sync.include_staging)

Only regular `.md` files below a store are copied. Hidden directories (.quarantine,
.trash, .approvals, ...) and symlinks never are. The graph and vector databases are not
copied: they are rebuilt from the stores.

Safety rules:
  * Secrets. Every file is scanned with engram_secrets before it is written to the
    working repo, with the same gate memory_stage_apply applies to what enters a store
    (SECRET_RE minus public values such as EVM addresses). A file with a finding is
    REFUSED: it is not copied and not committed, and the run exits 4 after pushing the
    rest. Findings are reported as `path (lines 3, 9)`, never as values. If the scanner
    cannot be loaded nothing is synced (it never fails open). A refused file keeps its
    last committed version in the repo.
  * History is never rewritten. There is no force push. If the remote has commits the
    working repo lacks, the run stops BEFORE touching anything (exit 3) and says how to
    look at them. `push --fast-forward` opts in to moving the working repo forward over
    a remote that is strictly ahead; a diverged history is always left to you.
  * The commit gate. The staged blobs are scanned again right before every commit; a flagged
    one is unstaged and restored to its last committed version, so a refused file is never
    committed even if its repo copy was edited too. Source stores are read with no-follow
    descriptors: a store reached through a symlink is read only as an alias of another store
    of the same selected tenant, otherwise it is refused (exit 4) and never read.
  * No credentials in config. A `sync.remote` that embeds a password or token is
    rejected, and every URL is shown with userinfo redacted. Authentication is your ssh
    key / agent or git credential helper; git never prompts (GIT_TERMINAL_PROMPT=0, no
    controlling terminal), and only the file, git, ssh, http and https transports run.
  * The working repo is untrusted: it holds whatever the remote contains. A fetched tree
    with a symlink or a submodule is never checked out, git runs with core.symlinks=false,
    and every read and write in the working repo, and in a restore destination, goes
    through directory descriptors with O_NOFOLLOW (temp files created O_EXCL, then
    renamed): a link anywhere on a path is refused (exit 1) before anything is read or
    written, and nothing is followed.
  * Restore writes nowhere by accident: `--to` needs an empty (or new) directory,
    `--apply` needs an empty live store, or `--force`, which first takes a backup with
    bin/engram_backup.py and aborts if that fails. Files not in the snapshot are never
    deleted.

Exit codes: 0 done (or nothing to do), 1 failed (remote unreachable, git error), 2 bad
usage or config, 3 the remote moved or diverged, 4 pushed, but the scanner refused files.

Python >= 3.9, standard library plus PyYAML (read engram.yaml, like engram_backup.py).
"""
from __future__ import annotations

import argparse
import contextlib
import datetime
import errno
import fcntl
import json
import os
import re
import stat
import subprocess
import sys
import time
from pathlib import Path

HOME = Path(os.environ.get("ENGRAM_BIN") or (Path.home() / ".claude"))
CONFIG_PATH = Path(os.environ.get("ENGRAM_CONFIG") or (HOME / "engram.yaml"))
SYNC_DIR = Path(os.environ.get("ENGRAM_SYNC_DIR") or (HOME / "sync"))

# bin/ is on sys.path for engram_secrets / engram_addons after install (flat ~/.claude)
# and in the repo (next to this file).
sys.path.insert(0, str(Path(__file__).resolve().parent))
if str(HOME) not in sys.path:
    sys.path.append(str(HOME))

EXIT_OK, EXIT_FAILED, EXIT_USAGE, EXIT_MOVED, EXIT_REFUSED = 0, 1, 2, 3, 4

UNTENANTED = "_untenanted"
MARKER = ".engram-sync.json"
LAYOUT = 1
DEFAULT_BRANCH = "main"
DEFAULT_INTERVAL = 79200  # the daemon's "daily" (see DEFAULT_INTERVALS there)
MIN_INTERVAL = 60
MAX_FILE_BYTES = 1024 * 1024
LOCAL_TIMEOUT = 120
NETWORK_TIMEOUT = 300
DEFAULT_AUTHOR = ("engram sync", "engram-sync@localhost")
ALLOWED_SCHEMES = ("ssh", "git+ssh", "ssh+git", "https", "http", "git", "file")
# Transports git may run for us, whatever the user's config says: no `ext::`, no ftp.
ALLOWED_PROTOCOLS = "file:git:ssh:http:https"


class SyncError(Exception):
    """A failure with a message safe to print, and the exit code it maps to."""

    def __init__(self, message, code=EXIT_FAILED):
        super().__init__(message)
        self.code = code


# --- redaction ---------------------------------------------------------------

_USERINFO_RE = re.compile(r"(?P<scheme>[A-Za-z][A-Za-z0-9+.\-]*://)(?P<user>[^/\s]*)@")
_LOGIN_ONLY_SCHEMES = ("ssh://", "git+ssh://", "ssh+git://", "git://")


def redact_url(text) -> str:
    """`scheme://userinfo@host` with the userinfo replaced by `***`, in any text.

    A bare login name on an ssh-like scheme (`ssh://git@host`) is not a secret and is
    kept; anything with a password (`user:secret@`), and every http(s)/other userinfo
    (a token is often the "user"), is masked."""
    def sub(match):
        scheme, user = match.group("scheme"), match.group("user")
        if scheme.lower() in _LOGIN_ONLY_SCHEMES and ":" not in user:
            return match.group(0)
        return scheme + "***@"

    return _USERINFO_RE.sub(sub, str(text if text is not None else ""))


def validate_remote(remote) -> str:
    """The remote as the string to give git, or a SyncError that does not echo it."""
    if not isinstance(remote, str) or not remote.strip():
        raise SyncError("sync.remote is required when addons.sync is git (a git URL or path)", EXIT_USAGE)
    remote = remote.strip()
    if remote.startswith("-"):
        raise SyncError("sync.remote must not start with '-'", EXIT_USAGE)
    if re.match(r"^[A-Za-z0-9+.\-]+::", remote):
        raise SyncError("sync.remote must not use a git remote-helper (`transport::address`)", EXIT_USAGE)
    if len(remote) > 1024 or re.search(r"[\s\x00-\x1f\x7f]", remote):
        raise SyncError("sync.remote must be a single-line git URL or path without whitespace", EXIT_USAGE)
    scheme = re.match(r"^([A-Za-z][A-Za-z0-9+.\-]*)://", remote)
    if scheme:
        name = scheme.group(1).lower()
        if name not in ALLOWED_SCHEMES:
            raise SyncError("sync.remote scheme '%s' is not supported (use ssh, https, git or file)" % name,
                            EXIT_USAGE)
        authority = remote[scheme.end():].split("/", 1)[0]
        if "@" in authority:
            user = authority.rsplit("@", 1)[0]
            if ":" in user or name in ("http", "https"):
                raise SyncError(
                    "sync.remote must not embed credentials (user:password@ or token@): "
                    "use an ssh key or a git credential helper", EXIT_USAGE)
    return remote


# --- config ------------------------------------------------------------------

def _is_component(value) -> bool:
    return isinstance(value, str) and bool(value) and value not in (".", "..") \
        and not any(c in value for c in "/\\\0")


class Settings:
    """The validated `sync:` block plus the tenants it applies to."""

    def __init__(self, cfg, require_remote=True):
        import engram_addons  # same directory; pure functions, no PyYAML needed

        self.mode = engram_addons.sync_mode(cfg)
        self.problem = engram_addons.sync_problem(cfg)
        self.enabled = engram_addons.sync_enabled(cfg)
        block = cfg.get("sync") if isinstance(cfg, dict) else None
        if block is None:
            block = {}
        if not isinstance(block, dict):
            raise SyncError("sync must be a mapping such as `sync: {remote: git@host:me/mem.git}`", EXIT_USAGE)
        known = {"remote", "branch", "interval_seconds", "include_staging", "tenants", "author"}
        extra = sorted(str(k) for k in block if k not in known)
        if extra:
            raise SyncError("unknown key under sync: %s (known: %s)" % (", ".join(extra), ", ".join(sorted(known))),
                            EXIT_USAGE)

        self.remote = None
        if block.get("remote") is not None or require_remote:
            self.remote = validate_remote(block.get("remote"))

        branch = block.get("branch", DEFAULT_BRANCH)
        if not isinstance(branch, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._/\-]{0,100}", branch.strip()) \
                or ".." in branch or branch.strip().endswith((".lock", "/", ".")) or "//" in branch:
            raise SyncError("sync.branch must be a plain branch name such as main", EXIT_USAGE)
        self.branch = branch.strip()

        interval = block.get("interval_seconds", DEFAULT_INTERVAL)
        if isinstance(interval, bool) or not isinstance(interval, int) or interval < MIN_INTERVAL:
            raise SyncError("sync.interval_seconds must be an integer of at least %d" % MIN_INTERVAL, EXIT_USAGE)
        self.interval_seconds = interval

        staging = block.get("include_staging", False)
        if not isinstance(staging, bool):
            raise SyncError("sync.include_staging must be true or false", EXIT_USAGE)
        self.include_staging = staging

        author = block.get("author") or {}
        if not isinstance(author, dict) or set(author) - {"name", "email"}:
            raise SyncError("sync.author must be a mapping with name and email", EXIT_USAGE)
        name = author.get("name", DEFAULT_AUTHOR[0])
        email = author.get("email", DEFAULT_AUTHOR[1])
        for label, value in (("name", name), ("email", email)):
            if not isinstance(value, str) or not value.strip() or re.search(r"[\x00-\x1f<>]", value):
                raise SyncError("sync.author.%s must be a non-empty single-line string" % label, EXIT_USAGE)
        self.author = (name.strip(), email.strip())

        self.stores = self._stores(cfg, block.get("tenants"))
        declared = self._declared(cfg)
        self._owned = {str(name): {str(s).strip() for s in ((entry or {}).get("slugs") or [])}
                       for name, entry in declared.items() if isinstance(entry, dict) or entry is None}
        self._tenancy = bool(declared)

    @staticmethod
    def _declared(cfg) -> dict:
        """The `tenants:` map, validated the way engram-config does, or {} for an install
        without tenants (absent, null or empty). Anything malformed is an error, never a
        silent fall back to "no tenancy": that would sync every store under projects/,
        including ones no tenant owns. So is a slug two tenants claim."""
        tenants = cfg.get("tenants") if isinstance(cfg, dict) else None
        if tenants is None:
            return {}
        if not isinstance(tenants, dict):
            raise SyncError("tenants: must be a mapping of tenant name to its settings; "
                            "sync is off until the config is fixed", EXIT_USAGE)
        owner = {}
        for name, entry in tenants.items():
            if not isinstance(name, str) or not name.strip():
                raise SyncError("tenants: every tenant name must be a non-empty string", EXIT_USAGE)
            if entry is not None and not isinstance(entry, dict):
                raise SyncError("tenants.%s must be a mapping" % name, EXIT_USAGE)
            slugs = (entry or {}).get("slugs")
            if slugs is None:
                continue
            if not isinstance(slugs, list) or not all(isinstance(slug, str) for slug in slugs):
                raise SyncError("tenants.%s.slugs must be a list of store names" % name, EXIT_USAGE)
            for slug in slugs:
                slug = slug.strip()
                if slug in owner and owner[slug] != name:
                    raise SyncError("store %s is claimed by tenants %s and %s; a store has one owner"
                                    % (slug, owner[slug], name), EXIT_USAGE)
                owner[slug] = name
        return tenants

    def _stores(self, cfg, wanted):
        """[(tenant label, slug)] the run covers, tenants in name order."""
        declared = self._declared(cfg)
        if wanted is not None and (not isinstance(wanted, list) or not all(isinstance(t, str) for t in wanted)):
            raise SyncError("sync.tenants must be a list of tenant names", EXIT_USAGE)
        if not declared:
            if wanted:
                raise SyncError("sync.tenants names %s but no tenants are configured" % ", ".join(wanted),
                                EXIT_USAGE)
            # Pre-tenancy install: every store under projects/ is the one identity's.
            projects = HOME / "projects"
            slugs = sorted(p.parent.name for p in projects.glob("*/memory") if p.is_dir()) \
                if projects.is_dir() else []
            return [(UNTENANTED, slug) for slug in slugs]
        unknown = [t for t in (wanted or []) if t not in declared]
        if unknown:
            raise SyncError("sync.tenants names unknown tenant(s) %s; configured: %s"
                            % (", ".join(unknown), ", ".join(sorted(map(str, declared)))), EXIT_USAGE)
        chosen = sorted(set(wanted)) if wanted else sorted(map(str, declared))
        stores = []
        for name in chosen:
            if not _is_component(name):
                raise SyncError("tenant name %r is not a single directory name" % name, EXIT_USAGE)
            entry = declared.get(name) or {}
            for slug in (entry.get("slugs") or []) if isinstance(entry, dict) else []:
                slug = str(slug).strip()
                if not _is_component(slug):
                    raise SyncError("tenant %s: slug %r is not a single directory name" % (name, slug), EXIT_USAGE)
                stores.append((name, slug))
        return stores

    def owns(self, tenant, slug) -> bool:
        """Whether (tenant, slug) is a configured live store, whatever sync.tenants says."""
        if not self._tenancy:
            return tenant == UNTENANTED
        return slug in self._owned.get(tenant, set())


def load_config() -> dict:
    try:
        import yaml
    except Exception:
        raise SyncError("PyYAML is required to read engram.yaml (pip install pyyaml, or use the engram venv)",
                        EXIT_USAGE)
    try:
        cfg = yaml.safe_load(CONFIG_PATH.read_text()) or {}
    except FileNotFoundError:
        return {}
    except Exception as error:
        raise SyncError("could not parse %s: %s" % (CONFIG_PATH, redact_url(error)), EXIT_USAGE)
    if not isinstance(cfg, dict):
        raise SyncError("%s is not a mapping" % CONFIG_PATH, EXIT_USAGE)
    return cfg


def store_dir(slug) -> Path:
    return HOME / "projects" / slug / "memory"


# --- the secret gate ---------------------------------------------------------

def _scanner():
    try:
        import engram_secrets
        engram_secrets.SECRET_RE, engram_secrets.public_values, engram_secrets.credentials
    except Exception as error:
        # Never fail open: an off-box copy without a scanner is exactly the leak this guards.
        raise SyncError("the secret scanner (engram_secrets.py) cannot be loaded (%s); nothing was synced"
                        % type(error).__name__, EXIT_FAILED)
    return engram_secrets


def scan_text(text, scanner=None):
    """1-based line numbers of findings in `text`; [] when it is clean.

    The gate memory_stage_apply uses on what enters a store: every SECRET_RE match is a
    finding unless it is a public value (an EVM or chain address, a plain path:
    engram_secrets.public_values) or frontmatter `originSessionId` metadata, and every
    recognised credential is one too."""
    sec = scanner or _scanner()
    public = sec.public_values(text)
    lines = set()
    for match in sec.SECRET_RE.finditer(text):
        value = match.group(0)
        if value.lower().startswith("originsessionid") or value in public:
            continue
        lines.add(text.count("\n", 0, match.start()) + 1)
    for credential in sec.credentials(text):
        at = text.find(credential)
        lines.add(text.count("\n", 0, at) + 1 if at >= 0 else 1)
    return sorted(lines)


# --- git ---------------------------------------------------------------------

class GitError(SyncError):
    pass


class Git:
    """`git -C <repo> ...` with no shell, no prompts and no hooks."""

    def __init__(self, repo: Path, settings: Settings):
        self.repo = repo
        self.settings = settings

    def env(self):
        env = dict(os.environ)
        env["GIT_TERMINAL_PROMPT"] = "0"
        env["GIT_ALLOW_PROTOCOL"] = ALLOWED_PROTOCOLS
        env["GIT_OPTIONAL_LOCKS"] = "0"
        env["LC_ALL"] = "C"
        for name in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_ASKPASS", "SSH_ASKPASS"):
            env.pop(name, None)
        return env

    def run(self, *args, network=False, input=None, check=True):
        cmd = ["git", "-C", str(self.repo),
               "-c", "core.hooksPath=/dev/null", "-c", "core.autocrlf=false",
               "-c", "core.safecrlf=false", "-c", "core.quotepath=false",
               "-c", "commit.gpgsign=false", "-c", "protocol.ext.allow=never",
               "-c", "core.excludesFile=/dev/null", "-c", "core.attributesFile=/dev/null",
               "-c", "core.symlinks=false",
               *args]
        try:
            proc = subprocess.run(
                cmd, env=self.env(), input=input, stdin=None if input else subprocess.DEVNULL,
                capture_output=True, timeout=NETWORK_TIMEOUT if network else LOCAL_TIMEOUT,
                start_new_session=True)  # no controlling tty: ssh cannot prompt
        except subprocess.TimeoutExpired:
            raise GitError("git %s timed out" % args[0])
        except FileNotFoundError:
            raise GitError("git is not installed")
        if check and proc.returncode != 0:
            raise GitError("git %s failed: %s" % (args[0], self.clean(proc.stderr or proc.stdout)))
        return proc

    def clean(self, data) -> str:
        text = data.decode("utf-8", "replace") if isinstance(data, bytes) else str(data)
        remote = self.settings.remote
        if remote:
            text = text.replace(remote, redact_url(remote))
        return redact_url(text).strip()[-400:] or "(no output)"

    def out(self, *args, **kw) -> str:
        return self.run(*args, **kw).stdout.decode("utf-8", "replace").strip()

    def head(self):
        proc = self.run("rev-parse", "--verify", "--quiet", "HEAD", check=False)
        return proc.stdout.decode().strip() if proc.returncode == 0 else None

    def ref(self, name):
        proc = self.run("rev-parse", "--verify", "--quiet", name + "^{commit}", check=False)
        return proc.stdout.decode().strip() if proc.returncode == 0 else None

    def is_ancestor(self, older, newer) -> bool:
        return self.run("merge-base", "--is-ancestor", older, newer, check=False).returncode == 0

    def count(self, rev_range) -> int:
        return int(self.out("rev-list", "--count", rev_range) or 0)


def ensure_repo(settings: Settings, create=True) -> Git:
    repo = SYNC_DIR / "repo"
    git = Git(repo, settings)
    if not (repo / ".git").exists():
        if not create:
            raise SyncError("no working repo yet (%s); run `engram_sync.py push` first" % repo, EXIT_FAILED)
        SYNC_DIR.mkdir(parents=True, exist_ok=True, mode=0o700)
        repo.mkdir(parents=True, exist_ok=True, mode=0o700)
        git.run("init", "-q")
    ref = "refs/heads/" + settings.branch
    current = git.out("symbolic-ref", "-q", "HEAD", check=False)
    if current != ref:
        if git.head():
            git.run("checkout", "-q", "-B", settings.branch)  # keeps the history, moves the name
        else:
            git.run("symbolic-ref", "HEAD", ref)
    if settings.remote:
        have = git.run("remote", "get-url", "origin", check=False)
        if have.returncode != 0:
            git.run("remote", "add", "origin", settings.remote)
        elif have.stdout.decode().strip() != settings.remote:
            git.run("remote", "set-url", "origin", settings.remote)
    return git


class RemoteState:
    """What the remote said, from `ls-remote` and a fetch of the one branch."""

    def __init__(self):
        self.reachable = False
        self.error = None
        self.sha = None  # the branch tip on the remote, None for a missing branch / empty remote


def probe_remote(git: Git, settings: Settings, fetch=True) -> RemoteState:
    state = RemoteState()
    proc = git.run("ls-remote", "--heads", "origin", "refs/heads/" + settings.branch, network=True, check=False)
    if proc.returncode != 0:
        state.error = git.clean(proc.stderr or proc.stdout)
        return state
    state.reachable = True
    line = proc.stdout.decode("utf-8", "replace").strip().splitlines()
    state.sha = line[0].split()[0] if line else None
    if state.sha and fetch:
        refspec = "+refs/heads/%s:refs/remotes/origin/%s" % (settings.branch, settings.branch)
        got = git.run("fetch", "--no-tags", "-q", "origin", refspec, network=True, check=False)
        if got.returncode != 0:
            state.reachable = False
            state.error = git.clean(got.stderr or got.stdout)
    return state


def relation(git: Git, remote_sha, fetched=True):
    """How the working repo's HEAD stands to the remote tip: empty-remote, same, ahead,
    behind, diverged, or unborn (no local commit yet). Without a fetch a tip this repo
    has never seen is `remote-has-new-commits`."""
    head = git.head()
    if remote_sha is None:
        return "empty-remote" if head else "unborn"
    if head is None:
        return "unborn"
    if head == remote_sha:
        return "same"
    if not git.ref(remote_sha):
        return "diverged" if fetched else "remote-has-new-commits"
    if git.is_ancestor(remote_sha, head):
        return "ahead"
    if git.is_ancestor(head, remote_sha):
        return "behind"
    return "diverged"


def moved_message(git: Git, settings: Settings, rel) -> str:
    where = SYNC_DIR / "repo"
    what = {"behind": "has commits this working repo does not",
            "diverged": "has a history that diverged from this working repo"}.get(rel, "moved")
    return ("the remote %s (branch %s). Nothing was changed or pushed and nothing is lost. "
            "Look: git -C %s log --oneline HEAD..origin/%s ; if the remote is only ahead, "
            "`engram_sync.py push --fast-forward` continues from it; if it diverged, reconcile in %s by hand"
            % (what, settings.branch, where, settings.branch, where))


# --- containment: the working repo and restore targets are not to be trusted ---
#
# Whatever a remote commit contains lands in the working repo, so a symlink there (say
# `alpha/-s1` -> another store) would make the mirror read, overwrite or delete files
# outside it. Two defences: a fetched tree with a symlink or submodule is never checked
# out (assert_safe_tree), and every read and write below goes through directory file
# descriptors with O_NOFOLLOW, so a link is refused where it is met, not followed.

_DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
_REFUSE_LINKS = ("it is a symlink or not a plain file or directory; nothing was read or written through it "
                 "and nothing was changed")


def _shown(text, limit=160) -> str:
    return ascii(str(text))[:limit]


def _unsafe(where):
    return SyncError("refusing %s: %s" % (_shown(where), _REFUSE_LINKS), EXIT_FAILED)


def assert_safe_tree(git: "Git", commit, what):
    """Refuse a commit whose tree holds anything but plain files (symlinks, submodules).
    Run on the exact commit BEFORE it is checked out."""
    raw = git.run("ls-tree", "-r", "-z", "--full-tree", commit).stdout
    for entry in raw.split(b"\0"):
        if not entry:
            continue
        meta, _, path = entry.partition(b"\t")
        mode = meta.split()[0].decode("ascii", "replace")
        if mode not in ("100644", "100755"):
            kind = {"120000": "symlink", "160000": "submodule"}.get(mode, "special entry (mode %s)" % mode)
            raise SyncError("%s has a %s at %s; a synced tree holds plain files only. Nothing was checked "
                            "out, mirrored or pushed" % (what, kind, _shown(path.decode("utf-8", "replace"))),
                            EXIT_FAILED)


class Tree:
    """A directory tree reached only through directory descriptors and O_NOFOLLOW.

    Paths are `a/b/c` strings relative to the root. A symlink, or anything that is not a
    plain file or directory, in any component is a SyncError."""

    def __init__(self, fd, label):
        self.fd, self.label = fd, label

    @classmethod
    def open(cls, path, follow_root=False):
        try:
            fd = os.open(str(path), os.O_RDONLY | os.O_DIRECTORY | (0 if follow_root else os.O_NOFOLLOW))
        except OSError as error:
            raise SyncError("cannot open %s as a directory (%s)" % (_shown(path), error.strerror),
                            EXIT_FAILED)
        return cls(fd, str(path))

    def close(self):
        os.close(self.fd)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    @staticmethod
    def _step(fd, name, create, label):
        try:
            try:
                return os.open(name, _DIR_FLAGS, dir_fd=fd)
            except FileNotFoundError:
                if not create:
                    return None
                try:
                    os.mkdir(name, 0o755, dir_fd=fd)
                except FileExistsError:
                    pass
                return os.open(name, _DIR_FLAGS, dir_fd=fd)
        except OSError as error:
            if error.errno in (errno.ELOOP, errno.ENOTDIR):
                raise _unsafe(label)
            raise SyncError("cannot open %s (%s)" % (_shown(label), error.strerror), EXIT_FAILED)

    def dir_fd(self, path, create=False):
        """An fd for the directory `path` (caller closes), or None when it does not exist."""
        fd = os.dup(self.fd)
        done = ""
        for part in [p for p in path.split("/") if p]:
            done += "/" + part
            nxt = self._step(fd, part, create, self.label + done)
            os.close(fd)
            if nxt is None:
                return None
            fd = nxt
        return fd

    def _parent(self, path, create):
        head, _, name = path.rpartition("/")
        return self.dir_fd(head, create), name

    def exists(self, path) -> bool:
        fd, name = self._parent(path, False)
        if fd is None:
            return False
        try:
            os.stat(name, dir_fd=fd, follow_symlinks=False)
            return True
        except FileNotFoundError:
            return False
        finally:
            os.close(fd)

    def check_file(self, path):
        """Refuse when `path` exists and is not a plain file (no creation, no reading)."""
        fd, name = self._parent(path, False)
        if fd is None:
            return
        try:
            try:
                mode = os.stat(name, dir_fd=fd, follow_symlinks=False).st_mode
            except FileNotFoundError:
                return
            if not stat.S_ISREG(mode):
                raise _unsafe(self.label + "/" + path)
        finally:
            os.close(fd)

    def read(self, path, limit=None) -> bytes:
        fd, name = self._parent(path, False)
        if fd is None:
            raise FileNotFoundError(path)
        try:
            try:
                leaf = os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd)
            except OSError as error:
                if error.errno in (errno.ELOOP, errno.ENOTDIR):
                    raise _unsafe(self.label + "/" + path)
                raise
            with os.fdopen(leaf, "rb") as handle:
                if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
                    raise _unsafe(self.label + "/" + path)
                return handle.read() if limit is None else handle.read(limit)
        finally:
            os.close(fd)

    def write(self, path, data, mode=0o644):
        """Create or replace `path`: an exclusively created temp file in the same directory,
        then a rename (which replaces a link at the name, never follows it)."""
        fd, name = self._parent(path, True)
        tmp = ".%s.%d.tmp" % (name, os.getpid())
        try:
            flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
            try:
                leaf = os.open(tmp, flags, mode, dir_fd=fd)
            except FileExistsError:  # a leftover of a crashed run: unlink does not follow
                os.unlink(tmp, dir_fd=fd)
                leaf = os.open(tmp, flags, mode, dir_fd=fd)
            with os.fdopen(leaf, "wb") as handle:
                handle.write(data)
            os.rename(tmp, name, src_dir_fd=fd, dst_dir_fd=fd)
        except BaseException:
            with contextlib.suppress(OSError):
                os.unlink(tmp, dir_fd=fd)
            raise
        finally:
            os.close(fd)

    def remove(self, path):
        fd, name = self._parent(path, False)
        if fd is None:
            return
        try:
            os.unlink(name, dir_fd=fd)
        except FileNotFoundError:
            pass
        finally:
            os.close(fd)

    def _walk(self, fd, prefix, out, label, skip_git):
        with os.scandir(fd) as entries:
            for entry in sorted(entries, key=lambda e: e.name):
                if skip_git and entry.name == ".git":
                    continue
                shown = label + "/" + entry.name
                if entry.is_symlink():
                    raise _unsafe(shown)
                if entry.is_dir(follow_symlinks=False):
                    child = self._step(fd, entry.name, False, shown)
                    try:
                        self._walk(child, prefix + entry.name + "/", out, shown, False)
                    finally:
                        os.close(child)
                elif entry.is_file(follow_symlinks=False):
                    out.append(prefix + entry.name)
                else:
                    raise _unsafe(shown)

    def files(self, path="", skip_git=False):
        """Every file below `path` (sorted, relative to it); [] when it is missing."""
        fd = self.dir_fd(path)
        if fd is None:
            return []
        out = []
        try:
            self._walk(fd, "", out, self.label + ("/" + path if path else ""), skip_git)
        finally:
            os.close(fd)
        return out

    def audit(self):
        """The whole working tree, `.git` aside, is plain files and directories."""
        try:
            mode = os.stat(".git", dir_fd=self.fd, follow_symlinks=False).st_mode
        except FileNotFoundError:
            mode = None
        if mode is not None and not stat.S_ISDIR(mode):
            raise _unsafe(self.label + "/.git")
        self.files("", skip_git=True)

    def prune(self, path):
        """Remove directories under `path` that hold nothing, never `path` itself."""
        fd = self.dir_fd(path)
        if fd is None:
            return
        try:
            self._prune(fd, self.label + "/" + path)
        finally:
            os.close(fd)

    def _prune(self, fd, label):
        with os.scandir(fd) as entries:
            names = [e.name for e in entries if e.is_dir(follow_symlinks=False) and not e.is_symlink()]
        for name in names:
            child = self._step(fd, name, False, label + "/" + name)
            if child is None:
                continue
            try:
                self._prune(child, label + "/" + name)
            finally:
                os.close(child)
            with contextlib.suppress(OSError):
                os.rmdir(name, dir_fd=fd)


# --- state, lock -------------------------------------------------------------

def load_state() -> dict:
    try:
        return json.loads((SYNC_DIR / "state.json").read_text())
    except Exception:
        return {}


def save_state(state: dict):
    SYNC_DIR.mkdir(parents=True, exist_ok=True, mode=0o700)
    tmp = SYNC_DIR / ("state.json.%d.tmp" % os.getpid())
    tmp.write_text(json.dumps(state, indent=1, sort_keys=True))
    os.replace(tmp, SYNC_DIR / "state.json")


def now_iso() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


@contextlib.contextmanager
def locked():
    SYNC_DIR.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(SYNC_DIR / "lock", os.O_CREAT | os.O_RDWR, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise SyncError("another engram_sync run holds the lock (%s); try again later" % (SYNC_DIR / "lock"),
                            EXIT_FAILED)
        yield
    finally:
        os.close(fd)


# --- the plan: what the stores say vs what the working repo holds ------------

class StorePlan:
    def __init__(self, tenant, slug):
        self.tenant, self.slug = tenant, slug
        self.prefix = "%s/%s" % (tenant, slug)
        self.files = {}      # rel -> bytes to be in the repo (clean files)
        self.refused = {}    # rel -> [line numbers]
        self.skipped = {}    # rel -> reason (not copied, not scanned)
        self.add, self.change, self.delete = [], [], []
        self.warning = None
        self.keep_repo = False  # leave the repo copy of this store alone (guard tripped)
        self.source_refused = None  # why the live store was not read at all (a link to somewhere else)

    def counts(self):
        return {"add": len(self.add), "change": len(self.change), "delete": len(self.delete),
                "refused": len(self.refused), "skipped": len(self.skipped), "files": len(self.files)}


def _walk_source(store: Tree, include_staging: bool):
    """(rel, why) for every candidate in a live store, read through no-follow descriptors:
    why is None for a regular `.md` file and a reason for something skipped (a symlink,
    which is never followed). Hidden directories are not entered, except `.staging` at the
    top when asked for."""
    out = []

    def walk(fd, prefix, label):
        with os.scandir(fd) as it:
            entries = sorted(it, key=lambda e: e.name)
        for entry in entries:
            rel = prefix + entry.name
            try:
                if entry.is_symlink():
                    out.append((rel, "symlink"))
                elif entry.is_dir(follow_symlinks=False):
                    if entry.name.startswith(".") and not (include_staging and entry.name == ".staging"
                                                           and not prefix):
                        continue
                    child = Tree._step(fd, entry.name, False, label + "/" + entry.name)
                    if child is None:
                        continue
                    try:
                        walk(child, rel + "/", label + "/" + entry.name)
                    finally:
                        os.close(child)
                elif entry.is_file(follow_symlinks=False):
                    if entry.name.endswith(".md") and not entry.name.startswith("."):
                        out.append((rel, None))
            except SyncError:
                out.append((rel, "symlink"))  # became a link under us: not followed
            except OSError:
                continue

    walk(store.fd, "", store.label)
    return sorted(out, key=lambda item: item[0])


def _open_source(settings: Settings, tenant, slug):
    """(store Tree | None, alias slug | None, refusal | None) for one live store.

    The store is opened below the engram dir without following a link at projects/, the
    slug or memory. A store that IS reached through a link is read only when it is an alias
    of another store the SAME selected tenant owns (a documented layout: the canonical
    store is synced once, under its own name). A link to anywhere else, another tenant's
    store included, is never read: tenant selection is what keeps one identity's memories
    out of another's repo."""
    try:
        return _live_store(slug), None, None
    except SyncError:
        pass
    real = os.path.realpath(store_dir(slug))
    for other_tenant, other_slug in settings.stores:
        if other_tenant != tenant or other_slug == slug:
            continue
        try:
            other = _live_store(other_slug)
        except SyncError:
            continue  # the candidate is itself a link: not a canonical store
        if other is None:
            continue
        other.close()
        if os.path.realpath(store_dir(other_slug)) == real:
            return None, other_slug, None
    return None, None, ("projects/%s/memory is reached through a symlink that is not another store of "
                        "tenant %s (or cannot be opened without following one): it was not read"
                        % (slug, tenant))


def _read_store(plan, store: Tree, settings: Settings, scanner):
    """Fill plan.files / refused / skipped from one live store."""
    for rel, why in _walk_source(store, settings.include_staging):
        if why:
            plan.skipped[rel] = why
            continue
        try:
            data = store.read(rel, limit=MAX_FILE_BYTES + 1)
        except SyncError:
            plan.skipped[rel] = "symlink"
            continue
        except OSError as error:
            plan.skipped[rel] = "unreadable (%s)" % type(error).__name__
            continue
        if len(data) > MAX_FILE_BYTES:
            plan.skipped[rel] = "larger than %d bytes" % MAX_FILE_BYTES
            continue
        if b"\0" in data:
            plan.skipped[rel] = "not text"
            continue
        lines = scan_text(data.decode("utf-8", "replace"), scanner) or \
            scan_text("%s/%s" % (plan.prefix, rel), scanner)  # the name becomes a file name
        if lines:
            plan.refused[rel] = lines if len(lines) < 50 else lines[:50]
        else:
            plan.files[rel] = data


def build_plan(settings: Settings, tree, allow_empty_store=False):
    scanner = _scanner()
    plans = []
    for tenant, slug in settings.stores:
        plan = StorePlan(tenant, slug)
        plans.append(plan)
        held = set(tree.files(plan.prefix)) if tree is not None else set()
        store, alias, refusal = _open_source(settings, tenant, slug)
        if refusal or alias:
            plan.keep_repo = True  # the repo copy of this store, if any, is left as it is
            if refusal:
                plan.source_refused = refusal
            else:
                plan.warning = ("projects/%s/memory is an alias of this tenant's store %s; it is synced once, "
                                "as %s" % (slug, alias, alias))
            continue
        if store is None:
            if held:
                plan.warning = "store directory %s is missing; its copy in the repo is left as it is" % store_dir(slug)
                plan.keep_repo = True
            continue
        try:
            _read_store(plan, store, settings, scanner)
        finally:
            store.close()
        if held and not plan.files and not plan.refused and not allow_empty_store:
            plan.warning = ("the store has no files but the repo holds %d for it; refusing to delete them all "
                            "(pass --allow-empty-store if that is intended)" % len(held))
            plan.keep_repo = True
            continue
        for rel, data in sorted(plan.files.items()):
            if rel not in held:
                plan.add.append(rel)
            elif tree.read(plan.prefix + "/" + rel) != data:
                plan.change.append(rel)
        # a refused file keeps its last committed version; everything else not live is deleted
        plan.delete = sorted(rel for rel in held if rel not in plan.files and rel not in plan.refused)
    return plans


def apply_plan(plans, tree: Tree):
    for plan in plans:
        if plan.keep_repo:
            continue
        for rel in plan.add + plan.change:
            tree.write(plan.prefix + "/" + rel, plan.files[rel])
        for rel in plan.delete:
            tree.remove(plan.prefix + "/" + rel)
        tree.prune(plan.prefix)  # directories this left empty, never the store dir itself


def totals(plans):
    keys = ("add", "change", "delete", "refused", "skipped", "files")
    return {key: sum(p.counts()[key] for p in plans) for key in keys}


def refused_report(plans):
    """The refusals as {path, lines}; the path is shown masked, because a file NAME can be
    the secret (the scanner reads names too)."""
    sec = _scanner()
    out = [{"path": sec.redact("%s/%s" % (p.prefix, rel))[0], "lines": lines}
           for p in plans for rel, lines in sorted(p.refused.items())]
    out += [{"path": p.prefix, "lines": [], "reason": p.source_refused} for p in plans if p.source_refused]
    return out


# --- push --------------------------------------------------------------------

def _record(result_ok, code, message, **extra):
    state = load_state()
    state["version"] = 1
    state["last_attempt"] = {"at": now_iso(), "ok": result_ok, "code": code, "message": message}
    state.update(extra)
    save_state(state)


def cmd_push(args, cfg) -> int:
    settings = Settings(cfg)
    if not settings.enabled:
        raise SyncError("sync is off: set addons.sync: git (%s)" % (settings.problem or "it is none"), EXIT_USAGE)
    out = {"ok": False}
    try:
        with locked():
            code = _push(args, settings, out)
    except SyncError as error:
        out.update(ok=False, error=str(error), code=error.code)
        try:
            _record(False, error.code, str(error))
        except OSError:
            pass
        if args.json:
            print(json.dumps(out, indent=1))
        else:
            sys.stderr.write("engram_sync: %s\n" % error)
        return error.code
    if args.json:
        print(json.dumps(out, indent=1))
    return code


def _say(args, out, text):
    out.setdefault("log", []).append(text)
    if not args.json:
        print(text)


def _restore_path(git: Git, tree: Tree, path):
    """Put one repo path back to its last committed version, or remove it if it never was."""
    if git.head() and git.run("cat-file", "-e", "HEAD:" + path, check=False).returncode == 0:
        git.run("checkout", "-q", "HEAD", "--", path)
    else:
        tree.remove(path)


def scan_staged(git: Git, scanner):
    """[(path, lines)] for every staged file that is not clean, read from the index blobs
    themselves (not from the working tree): the last look before a commit."""
    raw = git.run("diff", "--cached", "--raw", "-z", "--no-renames", "--diff-filter=ACMRT").stdout
    parts = raw.split(b"\0")
    entries, i = [], 0
    while i + 1 < len(parts) and parts[i].startswith(b":"):
        fields = parts[i][1:].split()
        entries.append((parts[i + 1].decode("utf-8", "surrogateescape"), fields[1].decode(), fields[3].decode()))
        i += 2
    blobs = _blobs(git, [sha for _, _, sha in entries]) if entries else {}
    found = []
    for path, mode, sha in entries:
        if mode not in ("100644", "100755"):
            found.append((path, [0]))  # a link or a submodule is never committed
            continue
        data = blobs[sha]
        lines = scan_text(data.decode("utf-8", "replace"), scanner) or scan_text(path, scanner)
        if b"\0" in data and not lines:
            lines = [0]
        if lines:
            found.append((path, lines))
    return found


def guard_commit(git: Git, tree: Tree, scanner):
    """Never commit a secret, whatever put it in the index.

    Any staged file the gate flags is unstaged and put back to its last committed version
    (removed if it never was one), so the commit carries every other change and the flagged
    file stays as it was last synced: aborting instead would block all files over one and,
    under the daemon, retry the same failure forever. The index is scanned again after
    that; if anything is still flagged the run aborts with nothing committed. Returns the
    findings, for the report."""
    found = scan_staged(git, scanner)
    if not found:
        return []
    for path, _lines in found:
        if git.head():
            git.run("reset", "-q", "HEAD", "--", path, check=False)
        else:
            git.run("rm", "-q", "--cached", "--ignore-unmatch", "--", path, check=False)
        _restore_path(git, tree, path)
    if scan_staged(git, scanner):
        raise SyncError("the staged files still hold a secret after unstaging the flagged ones; aborted, "
                        "nothing was committed or pushed", EXIT_FAILED)
    return found


def _push(args, settings: Settings, out) -> int:
    git = ensure_repo(settings)
    remote = probe_remote(git, settings)
    out["remote"] = {"url": redact_url(settings.remote), "branch": settings.branch,
                     "reachable": remote.reachable}
    rel = relation(git, remote.sha) if remote.reachable else None

    if rel == "unborn" and remote.sha:
        assert_safe_tree(git, remote.sha, "the remote history")
        git.run("checkout", "-q", "-f", "-B", settings.branch, remote.sha)
        _say(args, out, "adopted the remote history (%s) as the starting point" % remote.sha[:12])
        rel = "same"
    if rel in ("behind", "diverged"):
        if rel == "behind" and args.fast_forward:
            assert_safe_tree(git, remote.sha, "the remote history")
            git.run("reset", "-q", "--hard", remote.sha)
            _say(args, out, "fast-forwarded the working repo to the remote tip %s" % remote.sha[:12])
            rel = "same"
        else:
            raise SyncError(moved_message(git, settings, rel), EXIT_MOVED)

    repo = SYNC_DIR / "repo"
    with Tree.open(repo) as tree:
        tree.audit()  # nothing is read or written until the whole working tree is plain files
        plans = build_plan(settings, tree, allow_empty_store=args.allow_empty_store)
        for plan in plans:
            if plan.warning:
                _say(args, out, "warning: %s: %s" % (plan.prefix, plan.warning))
        changed = totals(plans)
        wrote = changed["add"] + changed["change"] + changed["delete"]
        if wrote and not tree.exists(MARKER):
            tree.write(MARKER, (json.dumps({"layout": LAYOUT, "path": "<tenant>/<slug>/<file in the store>"})
                                + "\n").encode())
        apply_plan(plans, tree)
        # A refused file keeps its last committed version: its repo copy is put back to it
        # (it may have been edited, or carry the same secret), never left dirty.
        for plan in plans:
            for rel in plan.refused:
                _restore_path(git, tree, plan.prefix + "/" + rel)

    # Stage exactly the stores this run owns (plus the marker), never a stray file.
    paths = [MARKER] + [p.prefix for p in plans if not p.keep_repo]
    staged_refused = []
    paths = [p for p in paths if os.path.lexists(repo / p)
             or git.run("ls-files", "--error-unmatch", "--", p, check=False).returncode == 0]
    git.run("reset", "-q", check=False)  # an index left over from a crashed run
    pending = ""
    if paths:
        git.run("add", "-A", "--", *paths)
        with Tree.open(repo) as tree:
            staged_refused = guard_commit(git, tree, _scanner())
        pending = git.out("status", "--porcelain", "--", *paths)
    commit = None
    if pending:
        user = ["-c", "user.name=" + settings.author[0], "-c", "user.email=" + settings.author[1]]
        subject = "sync: +%d ~%d -%d across %d store(s)" % (changed["add"], changed["change"], changed["delete"],
                                                           len([p for p in plans if not p.keep_repo]))
        body = "\n".join("%s: +%d ~%d -%d" % (p.prefix, len(p.add), len(p.change), len(p.delete))
                         for p in plans if p.add or p.change or p.delete)
        git.run(*user, "commit", "-q", "--no-verify", "--no-gpg-sign", "-m", subject, "-m", body or "-")
        commit = git.head()
        _say(args, out, "committed %s: %s" % (commit[:12], subject))
    else:
        _say(args, out, "no changes since the last sync; nothing committed")

    head = git.head()
    refused = refused_report(plans)
    sec = _scanner()
    refused += [{"path": sec.redact(path)[0], "lines": lines, "staged": True} for path, lines in staged_refused]
    out.update(changes=changed, commit=commit, head=head, refused=refused)
    code = EXIT_OK
    if not remote.reachable:
        local = ("; %s is committed locally and will be pushed on the next run" % head[:12]) if head else ""
        raise GitError("the remote is unreachable (%s)%s" % (remote.error or "no answer", local))
    if head:
        if remote.sha == head:
            _say(args, out, "remote already has %s; nothing to push" % head[:12])
        else:
            proc = git.run("push", "-q", "origin", "refs/heads/%s:refs/heads/%s" % (settings.branch, settings.branch),
                           network=True, check=False)
            if proc.returncode != 0:
                text = git.clean(proc.stderr or proc.stdout)
                if re.search(r"non-fast-forward|fetch first|rejected|stale info", text):
                    raise SyncError("the remote moved while pushing and refused it (no force push is ever "
                                    "made); %s is committed locally. " % head[:12]
                                    + moved_message(git, settings, "behind"), EXIT_MOVED)
                raise GitError("git push failed: %s" % text)
            _say(args, out, "pushed %s to %s (%s)" % (head[:12], redact_url(settings.remote), settings.branch))
            out["pushed"] = True
    else:
        _say(args, out, "nothing to sync yet: no store has any file")

    if refused:
        for item in refused:
            if item.get("reason"):
                msg = "REFUSED store %s: %s" % (item["path"], item["reason"])
            else:
                lines = ", ".join(str(n) for n in item["lines"][:10])
                msg = "REFUSED %s (secret scanner, line%s %s): not copied, not committed" % (
                    item["path"], "s" if len(item["lines"]) > 1 else "", lines)
            _say(args, out, msg)
        code = EXIT_REFUSED
    out.update(ok=True, code=code)
    state_extra = {"refused": refused}
    if out.get("pushed") or remote.sha == head:
        state_extra["last_push"] = {"at": now_iso(), "commit": head, "files": changed["files"]}
    _record(True, code, "pushed with %d refused file(s)" % len(refused) if refused else "ok", **state_extra)
    return code


# --- status ------------------------------------------------------------------

def cmd_status(args, cfg) -> int:
    report = {"enabled": False}
    code = EXIT_OK
    try:
        settings = Settings(cfg, require_remote=False)
        report["enabled"] = settings.enabled
        report["mode"] = settings.mode or "(unrecognised)"
        if settings.problem:
            report["problem"] = settings.problem
        if not settings.remote and settings.enabled:
            raise SyncError("sync.remote is required when addons.sync is git", EXIT_USAGE)
        report["remote"] = redact_url(settings.remote) if settings.remote else None
        report["branch"] = settings.branch
        report["include_staging"] = settings.include_staging
        report["interval_seconds"] = settings.interval_seconds
        report["stores"] = ["%s/%s" % s for s in settings.stores]
        state = load_state()
        report["last_attempt"] = state.get("last_attempt")
        report["last_push"] = state.get("last_push")
        report["refused"] = state.get("refused") or []
        repo = SYNC_DIR / "repo"
        report["repo"] = str(repo)
        report["repo_exists"] = (repo / ".git").exists()
        if settings.enabled and settings.remote:
            git = Git(repo, settings)
            head = git.head() if report["repo_exists"] else None
            report["head"] = head
            if report["repo_exists"]:
                with Tree.open(repo) as tree:
                    tree.audit()
                    plans = build_plan(settings, tree)
            else:
                plans = build_plan(settings, None)
            report["pending"] = totals(plans)
            report["pending"]["refused_files"] = refused_report(plans)
            if report["repo_exists"]:
                remote = probe_remote(git, settings, fetch=False)
                report["remote_reachable"] = remote.reachable
                report["remote_error"] = remote.error
                report["remote_head"] = remote.sha
                if remote.reachable:
                    rel = relation(git, remote.sha, fetched=False)
                    report["relation"] = rel
                    if rel == "ahead":
                        report["unpushed_commits"] = git.count("%s..HEAD" % remote.sha)
            else:
                # no working repo yet: probe the remote without creating one
                tmp = Git(Path("."), settings)
                proc = subprocess.run(
                    ["git", "-c", "protocol.ext.allow=never", "ls-remote", "--heads", "--", settings.remote,
                     "refs/heads/" + settings.branch],
                    env=tmp.env(), capture_output=True, timeout=NETWORK_TIMEOUT, stdin=subprocess.DEVNULL,
                    start_new_session=True)
                report["remote_reachable"] = proc.returncode == 0
                report["remote_error"] = None if proc.returncode == 0 else tmp.clean(proc.stderr)
                report["remote_head"] = (proc.stdout.decode().split() or [None])[0] if proc.returncode == 0 else None
    except SyncError as error:
        report["error"] = str(error)
        code = error.code
    except subprocess.TimeoutExpired:
        report["error"] = "the remote probe timed out"
        code = EXIT_FAILED
    if args.json:
        print(json.dumps(report, indent=1, sort_keys=True))
        return code
    _print_status(report)
    return code


def _print_status(r):
    print("sync:        %s" % ("on (git)" if r.get("enabled") else "off (addons.sync: %s)" % r.get("mode", "none")))
    if r.get("problem"):
        print("problem:     %s" % r["problem"])
    if r.get("error"):
        print("error:       %s" % r["error"])
    if not r.get("enabled"):
        return
    print("remote:      %s (branch %s)" % (r.get("remote"), r.get("branch")))
    print("stores:      %d (%s staging)" % (len(r.get("stores") or []),
                                           "with" if r.get("include_staging") else "without"))
    last = r.get("last_push")
    print("last push:   %s" % ("%s  %s" % (last["at"], last["commit"][:12]) if last else "never"))
    attempt = r.get("last_attempt")
    if attempt:
        print("last run:    %s  %s  %s" % (attempt["at"], "ok" if attempt["ok"] else "FAILED", attempt["message"]))
    pending = r.get("pending")
    if pending:
        print("pending:     +%d ~%d -%d (%d file(s) held by the scanner)"
              % (pending["add"], pending["change"], pending["delete"], pending["refused"]))
    if "remote_reachable" in r:
        if r["remote_reachable"]:
            rel = r.get("relation") or ("empty" if not r.get("remote_head") else "unknown")
            extra = " (%d unpushed commit(s))" % r["unpushed_commits"] if r.get("unpushed_commits") else ""
            print("remote:      reachable, %s%s" % (rel, extra))
        else:
            print("remote:      UNREACHABLE: %s" % r.get("remote_error"))
    for item in (r.get("pending") or {}).get("refused_files") or []:
        if item.get("reason"):
            print("refused:     store %s: %s" % (item["path"], item["reason"]))
        else:
            print("refused:     %s (lines %s)" % (item["path"], ", ".join(map(str, item["lines"][:10]))))


# --- restore -----------------------------------------------------------------

def _tree_files(git: Git, commit, prefix):
    """[(rel, sha)] of the regular files below `prefix/` at `commit`."""
    raw = git.run("ls-tree", "-r", "-z", "--full-tree", commit, "--", prefix + "/").stdout
    files = []
    for entry in raw.split(b"\0"):
        if not entry:
            continue
        meta, _, path = entry.partition(b"\t")
        mode, kind, sha = meta.decode().split()
        text = path.decode("utf-8", "surrogateescape")
        if kind != "blob" or mode not in ("100644", "100755"):
            continue  # symlinks and submodules are never restored
        rel = text[len(prefix) + 1:]
        parts = rel.split("/")
        if not text.startswith(prefix + "/") or any(p in ("", ".", "..") for p in parts) or "\\" in rel:
            raise SyncError("the snapshot holds an unsafe path; refusing to restore it", EXIT_FAILED)
        if not _restorable(parts):
            continue  # not something push ever writes: never restored (see _restorable)
        files.append((rel, sha))
    return files


def _restorable(parts) -> bool:
    """Whether a snapshot path is one `push` could have written: a non-hidden `.md` file,
    in no hidden directory except `.staging` at the top (`_walk_source`'s allow-list).
    The remote is not trusted, so anything else it holds (an `.approvals/` proposal, a
    script, a config file) is never written into a live store."""
    *dirs, name = parts
    if not name.endswith(".md") or name.startswith("."):
        return False
    return all(not d.startswith(".") or (i == 0 and d == ".staging") for i, d in enumerate(dirs))


def _blobs(git: Git, shas):
    """sha -> bytes through one `git cat-file --batch`."""
    proc = git.run("cat-file", "--batch", input=("\n".join(shas) + "\n").encode())
    data, pos, out = proc.stdout, 0, {}
    for sha in shas:
        end = data.index(b"\n", pos)
        header = data[pos:end].split()
        if len(header) != 3 or header[1] != b"blob":
            raise SyncError("could not read a stored file from the repo", EXIT_FAILED)
        size = int(header[2])
        out[sha] = data[end + 1:end + 1 + size]
        pos = end + 1 + size + 1
    return out


def _choose_commit(git: Git, settings: Settings, at):
    if at:
        if at.startswith("-") or not re.fullmatch(r"[A-Za-z0-9._/~^@{}:\-]{1,200}", at):
            raise SyncError("--at must be a commit id, branch or tag", EXIT_USAGE)
        proc = git.run("rev-parse", "--verify", "--quiet", "--end-of-options", at + "^{commit}", check=False)
        if proc.returncode != 0:
            raise SyncError("--at %s is not a commit in the working repo (fetched at %s)" % (at, SYNC_DIR / "repo"),
                            EXIT_FAILED)
        return proc.stdout.decode().strip()
    head = git.head()
    remote = git.ref("refs/remotes/origin/" + settings.branch)
    if head and remote and head != remote and git.is_ancestor(head, remote):
        return remote  # the remote is strictly ahead: that is the latest
    commit = head or remote
    if not commit:
        raise SyncError("the working repo has no commits and the remote branch %s has none: nothing to restore"
                        % settings.branch, EXIT_FAILED)
    return commit


def _empty_target(target: Path):
    if target.is_symlink():
        raise SyncError("--to %s is a symlink; give a real directory" % target, EXIT_USAGE)
    if target.exists():
        if not target.is_dir():
            raise SyncError("--to %s exists and is not a directory" % target, EXIT_USAGE)
        if any(target.iterdir()):
            raise SyncError("--to %s is not empty; restore only writes into an empty directory" % target,
                            EXIT_USAGE)


def _live_store(slug, create=False):
    """The live store as a Tree, every component below the engram dir (projects, the slug,
    memory) opened without following links; None when it does not exist yet."""
    with Tree.open(HOME, follow_root=True) as home:  # the engram dir itself is the operator's
        fd = home.dir_fd("projects/%s/memory" % slug, create=create)
    return None if fd is None else Tree(fd, "%s/projects/%s/memory" % (HOME, slug))


def _store_is_empty(store) -> bool:
    if store is None:
        return True
    with os.scandir(store.fd) as entries:
        return next(iter(entries), None) is None


def _check_destination(store, files):
    """Before anything is written: no component of any destination path is a link."""
    for rel, _sha in files:
        store.check_file(rel)


def _pre_restore_backup():
    script = next((p for p in (Path(__file__).resolve().parent / "engram_backup.py", HOME / "engram_backup.py")
                   if p.is_file()), None)
    if script is None:
        raise SyncError("engram_backup.py is not installed, so no pre-restore backup can be made; "
                        "nothing was restored", EXIT_FAILED)
    try:
        proc = subprocess.run([sys.executable, str(script), "backup"], capture_output=True, text=True,
                              timeout=3600, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        raise SyncError("the pre-restore backup timed out; nothing was restored", EXIT_FAILED)
    if proc.returncode != 0:
        tail = redact_url((proc.stderr or proc.stdout or "")[-300:]).strip()
        raise SyncError("the pre-restore backup (engram_backup.py backup) failed, so nothing was restored: %s"
                        % (tail or "exit %d" % proc.returncode), EXIT_FAILED)


def cmd_restore(args, cfg) -> int:
    settings = Settings(cfg)
    tenant = args.tenant
    declared = settings._declared(cfg)
    if not tenant:
        if declared:
            raise SyncError("--tenant is required; configured tenants: %s" % ", ".join(sorted(map(str, declared))),
                            EXIT_USAGE)
        tenant = UNTENANTED
    if not _is_component(tenant) or not _is_component(args.slug):
        raise SyncError("--tenant and --slug must each be one directory name", EXIT_USAGE)
    if args.to and args.apply:
        raise SyncError("use either --to <dir> or --apply, not both", EXIT_USAGE)
    if args.apply and not settings.owns(tenant, args.slug):
        raise SyncError("%s/%s is not a store this install syncs (check tenants and sync.tenants); "
                        "--apply writes only to a configured store" % (tenant, args.slug), EXIT_USAGE)
    if args.force and not args.apply:
        raise SyncError("--force only applies to --apply", EXIT_USAGE)
    target = Path(args.to).expanduser() if args.to else None
    if target is not None:
        _empty_target(target)

    with locked():
        git = ensure_repo(settings)
        remote = probe_remote(git, settings)
        if not remote.reachable and not git.head():
            raise GitError("the remote is unreachable (%s) and there is no local copy to restore from"
                           % (remote.error or "no answer"))
        if git.head() is None and remote.sha:
            assert_safe_tree(git, remote.sha, "the remote history")
            git.run("checkout", "-q", "-f", "-B", settings.branch, remote.sha)
        commit = _choose_commit(git, settings, args.at)
        prefix = "%s/%s" % (tenant, args.slug)
        files = _tree_files(git, commit, prefix)
        if not files:
            raise SyncError("no files for %s at %s; `git -C %s ls-tree --name-only %s` lists the stores"
                            % (prefix, commit[:12], SYNC_DIR / "repo", commit[:12]), EXIT_FAILED)
        live = store_dir(args.slug) if args.apply else None
        where = live if args.apply else target
        mode = "apply" if args.apply else "to" if target else "dry-run"
        print("restore %s at %s: %d file(s) -> %s" % (prefix, commit[:12], len(files), where or "(nowhere: dry run)"))

        if args.dry_run or mode == "dry-run":
            for rel, _ in files[:20]:
                print("  would write %s" % rel)
            if len(files) > 20:
                print("  ... and %d more" % (len(files) - 20))
            if mode == "dry-run":
                print("dry run: nothing was written. Add --to <empty dir>, or --apply for the live store.")
            if mode == "apply":
                store = _live_store(args.slug)
                try:
                    if store is not None:
                        _check_destination(store, files)
                    state = "empty or missing" if _store_is_empty(store) else \
                        "NOT empty (--force makes a backup first)"
                finally:
                    if store is not None:
                        store.close()
                print("the live store %s is %s" % (live, state))
            return EXIT_OK

        blobs = _blobs(git, [sha for _, sha in files])
        if mode == "to":
            target.mkdir(parents=True, exist_ok=True, mode=0o700)
            with Tree.open(target) as dest:
                for rel, sha in files:
                    dest.write(rel, blobs[sha])
            print("restored %d file(s) into %s" % (len(files), target))
            return EXIT_OK

        # --apply: the live store. Every component of every destination is checked for links
        # first (nothing is created, backed up or written through one), then written
        # file by file through no-follow descriptors.
        store = _live_store(args.slug)
        try:
            if store is not None:
                _check_destination(store, files)
            occupied = not _store_is_empty(store)
        finally:
            if store is not None:
                store.close()
        if occupied and not args.force:
            raise SyncError("the live store %s is not empty. Nothing was changed. Restore into an empty "
                            "directory with --to and compare, or pass --force (a backup is taken first)" % live,
                            EXIT_USAGE)
        if occupied:
            _pre_restore_backup()
            print("pre-restore backup done (engram_backup.py backup)")
        fresh = overwritten = 0
        with _live_store(args.slug, create=True) as store:
            _check_destination(store, files)  # again: the backup took a while
            for rel, sha in files:
                existed = store.exists(rel)
                store.write(rel, blobs[sha])
                overwritten += existed
                fresh += not existed
        print("restored %d file(s) into %s (%d new, %d overwritten; files not in the snapshot were left alone)"
              % (len(files), live, fresh, overwritten))
        print("the graph and vector indexes are derived: the daemon's graph and vector tasks pick the files up, "
              "or re-index now")
    return EXIT_OK


# --- main --------------------------------------------------------------------

def build_parser():
    parser = argparse.ArgumentParser(prog="engram_sync.py", description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    push = sub.add_parser("push", help="mirror the stores into the working repo, commit and push")
    push.add_argument("--fast-forward", action="store_true",
                      help="when the remote is strictly ahead, move the working repo to it first")
    push.add_argument("--allow-empty-store", action="store_true",
                      help="let an empty store delete its copy in the repo (default: refuse)")
    push.add_argument("--json", action="store_true")
    status = sub.add_parser("status", help="last push, pending changes, remote reachability")
    status.add_argument("--json", action="store_true")
    restore = sub.add_parser("restore", help="write one store back from a commit")
    restore.add_argument("--tenant", help="tenant name (omit on an install without tenants)")
    restore.add_argument("--slug", required=True)
    restore.add_argument("--at", metavar="COMMIT", help="commit, branch or tag (default: the latest)")
    restore.add_argument("--to", metavar="DIR", help="write into this EMPTY (or new) directory")
    restore.add_argument("--apply", action="store_true", help="restore into the live store path")
    restore.add_argument("--force", action="store_true",
                         help="with --apply on a non-empty store: take an engram_backup backup first")
    restore.add_argument("--dry-run", action="store_true", help="list what would be written (the default "
                         "when neither --to nor --apply is given)")
    return parser


VALUE_FLAGS = ("--tenant", "--slug", "--at", "--to")


def _join_values(argv):
    """`--slug -root-proj`: store slugs start with a dash, which argparse would take for
    an option. A value flag followed by a single-dash token gets `=` between them."""
    out, i = [], 0
    while i < len(argv):
        token = argv[i]
        nxt = argv[i + 1] if i + 1 < len(argv) else None
        if token in VALUE_FLAGS and nxt is not None and nxt.startswith("-") and not nxt.startswith("--"):
            out.append("%s=%s" % (token, nxt))
            i += 2
        else:
            out.append(token)
            i += 1
    return out


def main(argv=None) -> int:
    args = build_parser().parse_args(_join_values(list(sys.argv[1:] if argv is None else argv)))
    try:
        cfg = load_config()
        return {"push": cmd_push, "status": cmd_status, "restore": cmd_restore}[args.command](args, cfg)
    except SyncError as error:
        sys.stderr.write("engram_sync: %s\n" % error)
        return error.code
    except KeyboardInterrupt:
        return EXIT_FAILED


if __name__ == "__main__":
    sys.exit(main())
