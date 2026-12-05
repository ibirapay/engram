"""engram_tenant.py — agent identity, and the boundary between identities.

The Python mirror of the Rust `engram-tenant` crate. Both have to exist and both
have to agree, for the same reason the embedding-space fingerprint is pinned in
two languages: Python *writes* the indexes (the daemon, graph_sync, vector_sync)
and Rust *reads* them. If the two disagree about which collection or which
Graphiti group belongs to a tenant, the write goes one place and the read goes
another — and the symptom is not an error, it is an index that looks empty.

A tenant is one agent's world: the memory stores it owns, the Obsidian vault it
reads, the Qdrant collections it searches, the Neo4j group it writes.

Two rules carried over from the Rust side deliberately:

- **An absent tenant is never a default.** With tenancy configured, a missing
  tenant is refused even when only one is defined. "Obviously the only one" is
  how a default gets established that silently becomes wrong the day a second
  tenant appears.
- **Legacy is a tenant too.** An install with no ``tenants:`` block — which is
  every install that exists today — resolves to a legacy tenant reading the
  configured collection and Graphiti's historical ``canonical`` group, so the
  upgrade path is one code path rather than a branch at every call site.

See ``tests/test_tenant_parity.py``, which pins the names both languages derive.
"""
import os
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
if str(Path.home() / ".claude") not in sys.path:
    sys.path.append(str(Path.home() / ".claude"))

# Graphiti's historical single group: engram wrote this literal for every memory
# in every store, which is why the graph leg crossed projects. Retained ONLY for
# the legacy tenant.
LEGACY_GRAPH_GROUP = "canonical"

DEFAULT_MEMORY_COLLECTION = "engram_memory"
DEFAULT_WIKI_COLLECTION = "engram_wiki"
DEFAULT_AGENT_SUBTREE = "_agent"


class TenantError(Exception):
    """A tenant could not be resolved, or a path left its vault."""


def _cfg(cfg=None):
    if cfg is not None:
        return cfg
    import memory_ai  # the config loader; imported lazily to avoid a cycle

    return memory_ai.load()


def tenancy_enabled(cfg=None) -> bool:
    """Whether this install uses tenancy at all.

    An empty/absent ``tenants:`` block means "tenancy off", never "no tenant
    matched" — that distinction is the whole upgrade path.
    """
    return bool((_cfg(cfg).get("tenants") or {}))


def is_store_component(slug: str) -> bool:
    """Mirrors engram_paths::is_store_component: a slug is joined onto
    ``projects/`` as ONE directory name, so ``..``, ``/abs`` or ``a/b`` would make
    a store path that leaves the projects root."""
    return bool(slug) and slug not in (".", "..") and not any(c in slug for c in "/\\\0")


def _validate(block: dict) -> None:
    """The isolation rules Rust's Config::validate enforces at load, so a Python
    process never runs on a config every Rust binary would refuse."""
    vaults, owners = {}, {}
    for name, entry in block.items():
        if name == LEGACY_GRAPH_GROUP:
            raise TenantError(f"tenant name {name!r} is reserved: it is the legacy shared graph group")
        for slug in (entry or {}).get("slugs") or []:
            slug = str(slug).strip()
            if not is_store_component(slug):
                raise TenantError(f"tenant {name!r} slug {slug!r} must be one directory name")
            if owners.setdefault(slug, name) != name:
                raise TenantError(f"slug {slug!r} is claimed by both {owners[slug]!r} and {name!r}; "
                                  "a memory store belongs to exactly one tenant")
        vault = ((entry or {}).get("vault") or "").strip()
        if vault:
            try:  # must exist now: a later-created path could be a symlink into another vault
                real = Path(vault).resolve(strict=True)
            except OSError as error:
                raise TenantError(f"tenant {name!r} vault {vault!r} must be an existing directory: {error}")
            for other, first in vaults.items():
                if real == other or other in real.parents or real in other.parents:
                    raise TenantError(f"vault {vault!r} overlaps the vault of {first!r}; "
                                      "tenant vaults must be disjoint directories")
            vaults[real] = name


def _tenants(cfg) -> dict:
    block = cfg.get("tenants") or {}
    block = block if isinstance(block, dict) else {}
    _validate(block)
    return block


class Tenant:
    """A resolved agent identity. Build with :func:`resolve`."""

    def __init__(self, name, cfg):
        store = _tenants(cfg)
        entry = (store.get(name) or {}) if name else {}
        vector = cfg.get("vector_store") or {}
        memory_base = (vector.get("collection") or DEFAULT_MEMORY_COLLECTION).strip()
        wiki_base = (vector.get("wiki_collection") or DEFAULT_WIKI_COLLECTION).strip()

        self.name = name  # None == the legacy, pre-tenancy identity
        self.slugs = [str(s).strip() for s in (entry.get("slugs") or []) if str(s).strip()]
        vault = (entry.get("vault") or "").strip()
        self.vault = Path(vault) if vault else None
        self.agent_subtree = (entry.get("agent_subtree") or DEFAULT_AGENT_SUBTREE).strip()
        self.extract_facts = bool(entry.get("extract_facts"))
        # Suffixed per tenant, matching Rust's `format!("{base}__{name}")`. The
        # collection name IS the tenant boundary for vectors: reaching another
        # identity's points requires naming its collection, rather than merely
        # forgetting a filter clause.
        self.memory_collection = f"{memory_base}__{name}" if name else memory_base
        self.wiki_collection = f"{wiki_base}__{name}" if name else wiki_base

    @property
    def is_legacy(self) -> bool:
        return self.name is None

    @property
    def label(self) -> str:
        return self.name or "(untenanted)"

    @property
    def graph_group(self) -> str:
        """The Graphiti ``group_id`` / native ``tenant`` property."""
        return self.name or LEGACY_GRAPH_GROUP

    def owns_slug(self, slug: str) -> bool:
        """The legacy tenant owns everything: on a pre-tenancy install there is
        no boundary, and every existing caller passes a slug resolved the usual
        way. A named tenant owns only what it declares."""
        return self.is_legacy or (slug or "").strip() in self.slugs

    def choose_slug(self, cli=None, derived="") -> str:
        slug = self._choose_slug(cli, derived)
        if not is_store_component(slug):
            raise TenantError(f"memory store {slug!r} is not a single directory name")
        return slug

    def _choose_slug(self, cli=None, derived="") -> str:
        """Which of this tenant's stores to use.

        Mirrors ``Tenant::choose_slug``. The derived slug comes from the working
        directory, which on a multi-tenant host is frequently some *other*
        tenant's project — so it is a hint, not an authority.
        """
        cli = (cli or "").strip()
        if cli:
            if not self.owns_slug(cli):
                raise TenantError(
                    f"tenant {self.label!r} does not own memory store {cli!r}; "
                    "it belongs to another identity"
                )
            return cli
        derived = (derived or "").strip()
        if self.is_legacy or self.owns_slug(derived):
            return derived
        if len(self.slugs) == 1:
            return self.slugs[0]
        raise TenantError(
            f"tenant {self.label!r} owns several memory stores "
            f"({', '.join(self.slugs)}) and none matches the current directory "
            f"({derived!r}); pass --slug to choose one"
        )

    def vault_root(self) -> Path:
        if self.vault is None:
            raise TenantError(f"tenant {self.label!r} has no vault configured")
        try:
            return self.vault.resolve(strict=True)
        except OSError as error:
            raise TenantError(
                f"vault for tenant {self.label!r} is not readable at {self.vault}: {error}"
            ) from error

    def resolve_in_vault(self, relative) -> Path:
        """Resolve a vault-relative path, refusing anything that leaves the vault.

        This is the function that makes the isolation claim true on disk. A
        symlink inside one tenant's vault pointing at another's, or a ``..``
        walked up out of it, would otherwise hand an agent the other identity's
        documents while every database filter stayed perfectly correct.
        """
        root = self.vault_root()
        relative = Path(relative)
        # Shape first: cheap, no filesystem, and it rejects the ordinary
        # ../../etc/passwd case before anything is opened.
        if relative.is_absolute() or any(part in ("..", "~") for part in relative.parts):
            raise TenantError(f"{relative} must be a relative path inside the vault")
        # Then resolve symlinks and re-check. Checking the joined path textually
        # would pass a `leak -> /vaults/other` symlink, since it IS under root.
        resolved = (root / relative).resolve()
        if root != resolved and root not in resolved.parents:
            raise TenantError(f"{relative} escapes the vault of tenant {self.label!r}")
        return resolved

    def resolve_for_agent_write(self, relative) -> Path:
        """As :meth:`resolve_in_vault`, and additionally confined to the
        agent-writable subtree.

        Two separate checks on purpose: containment keeps an agent inside its own
        vault, and this keeps it out of the human-authored part of that vault.
        """
        resolved = self.resolve_in_vault(relative)
        writable = self.resolve_in_vault(self.agent_subtree)
        if writable != resolved and writable not in resolved.parents:
            raise TenantError(
                f"{relative} is outside the agent-writable subtree "
                f"{self.agent_subtree!r}; agents may only write there"
            )
        return resolved


def resolve(cfg=None, requested=None) -> Tenant:
    """Resolve the active tenant, or explain precisely why there isn't one.

    ``requested`` is the ``--tenant`` flag; ``ENGRAM_TENANT`` is consulted when
    it is absent. Every refusal lists the configured tenants, because the
    operator's next action is always to pick one.
    """
    cfg = _cfg(cfg)
    requested = (requested or os.environ.get("ENGRAM_TENANT") or "").strip()
    tenants = _tenants(cfg)
    if not tenants:
        if requested:
            raise TenantError(
                f"--tenant {requested!r} was given but no tenants are configured; "
                "add a 'tenants:' block to engram.yaml first"
            )
        return Tenant(None, cfg)
    available = ", ".join(sorted(tenants))
    if not requested:
        raise TenantError(
            f"--tenant is required: this install defines tenants ({available}). "
            "Pass --tenant <name> or set ENGRAM_TENANT"
        )
    if requested not in tenants:
        raise TenantError(
            f"unknown tenant {requested!r}; configured tenants are {available}"
        )
    return Tenant(requested, cfg)


def names(cfg=None) -> list:
    """Configured tenant names, sorted — what the daemon iterates."""
    return sorted(_tenants(_cfg(cfg)))


_PIN_VAR = "CLAUDE_MEMORY_SLUG"
_PIN_BLANK = " \t"
# Unquoted-word characters the shell would interpret (expansion, quoting,
# command separators, redirection, grouping, tilde, brace expansion): not
# representable here. `{` is refused wherever it appears: `export X=-a{b,c}`
# brace-expands in bash (to `export X=-ab X=-ac`) while the bare form leaves it
# literal, and one rule for both is simpler than modelling the difference.
_PIN_UNQUOTED_SPECIAL = set("$`\\\"';&|<>(){~")
_PIN_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
# Names bash itself owns. Assigning the first six in a sourced file aborts a `set -e` shell
# (readonly), and POSIXLY_CORRECT=<anything> silently switches the shell to POSIX mode, so a
# file that does either is refused like any other line outside the grammar. A bare
# `export NAME` sets nothing and stays supported. Twin: SHELL_RESERVED in engram-paths.
_PIN_RESERVED = frozenset(
    ("UID", "EUID", "PPID", "SHELLOPTS", "BASHOPTS", "BASH_VERSINFO", "POSIXLY_CORRECT")
)
RESERVED_WHY = "assignment to a shell-reserved variable"
_pin_warned = False


def _pin_value(rest: str):
    """The VALUE part of one ``NAME=<rest>`` assignment: ``(value, None)``
    or ``(None, why_unsupported)``. Mirrors ``parse_pin_value`` in engram-paths."""
    if any((ord(c) < 32 and c != "\t") or ord(c) == 127 for c in rest):
        return None, "control character"
    if rest[:1] in ('"', "'"):
        quote = rest[0]
        end = rest.find(quote, 1)
        if end < 0:
            return None, "unterminated quote"
        value, tail = rest[1:end], rest[end + 1:]
        if quote == '"' and any(c in value for c in "$`\\"):
            return None, "expansion or backslash inside double quotes"
        if tail[:1] not in ("", " ", "\t"):
            return None, "quoted value glued to more text"
    else:
        i = 0
        while i < len(rest) and rest[i] not in _PIN_BLANK:
            i += 1
        value, tail = rest[:i], rest[i:]
        if any(c in _PIN_UNQUOTED_SPECIAL for c in value):
            return None, "shell metacharacter in unquoted value"
    tail = tail.lstrip(_PIN_BLANK)
    if tail and not tail.startswith("#"):
        return None, "extra words after the value"
    return value, None


def _env_line(line: str):
    """Classify one ``engram.env`` line against the allow-list grammar (see
    ``parse_env_pin``): ``(name, value)`` for an assignment, ``None`` for a blank,
    a full-line comment or a bare ``export NAME...``; raises ``ValueError(why)``
    for anything else. Mirrors ``parse_env_line`` in engram-paths."""
    body = line.lstrip(_PIN_BLANK)
    if not body or body.startswith("#"):
        return None
    if any((ord(c) < 32 and c != "\t") or ord(c) == 127 for c in body):
        raise ValueError("control character")
    exported = False
    if body.startswith("export") and body[6:7] in (" ", "\t"):
        exported = True
        body = body[6:].lstrip(_PIN_BLANK)
        if body.startswith("--") and body[2:3] in (" ", "\t"):
            body = body[2:].lstrip(_PIN_BLANK)
    m = _PIN_NAME.match(body)
    if not m:
        raise ValueError("not a blank line, a comment, NAME=VALUE or export NAME")
    name, rest = m.group(), body[m.end():]
    if rest.startswith("="):
        if name in _PIN_RESERVED:
            raise ValueError(RESERVED_WHY)
        value, why = _pin_value(rest[1:])
        if why:
            raise ValueError(why)
        return name, value
    if not exported:
        raise ValueError("not a blank line, a comment, NAME=VALUE or export NAME")
    # Bare `export NAME [NAME...] [# comment]`: sets nothing, changes no value.
    while rest:
        if rest[0] not in _PIN_BLANK:
            raise ValueError("unsupported text after export NAME")
        rest = rest.lstrip(_PIN_BLANK)
        if not rest or rest.startswith("#"):
            return None
        m = _PIN_NAME.match(rest)
        if not m:
            raise ValueError("unsupported text after export NAME")
        rest = rest[m.end():]
    return None


def parse_env_pin(text: str):
    """``(slug_or_None, problem_or_None)`` for the contents of an ``engram.env``.

    The file is shell-sourced by ``memory_lib.sh``, but only a strict allow-list
    of it is understood here. EVERY line must be one of

    (a) blank (only spaces/tabs);
    (b) a full-line comment (optional leading blanks, then ``#``);
    (c) an assignment ``[blanks][export[blanks][-- ]]NAME=VALUE[blanks][#comment]``,
        ``NAME`` = ``[A-Za-z_][A-Za-z0-9_]*``;
    (d) a bare export ``[blanks]export[blanks][-- ]NAME[blanks NAME...][#comment]``
        (no ``=``).

    An assignment (c) whose NAME is a variable bash itself owns (``UID``, ``EUID``,
    ``PPID``, ``SHELLOPTS``, ``BASHOPTS``, ``BASH_VERSINFO``, ``POSIXLY_CORRECT``) is
    refused with "assignment to a shell-reserved variable": the first six abort a
    ``set -e`` shell and the last switches it to POSIX mode. A bare export of
    those names (d) sets nothing and stays supported.

    A line outside (a)-(d) (heredoc, ``if``/``fi``, function, subshell, line
    continuation, ``&&``/``||``/``|`` at a line end, an assignment whose quote is
    left open, ``return``/``exit``, ``source``, ``unset``, anything else) makes
    the WHOLE file unsupported: no pin, ``problem`` says which line and why.
    Otherwise the pin is the VALUE of the LAST (c) line whose NAME is
    ``CLAUDE_MEMORY_SLUG``; (d) lines and assignments to other names never change
    it, an empty last value is no pin, and mentions of the name in a comment are
    irrelevant. This agrees with real bash on every supported file
    (tests/fixtures/engram_env_pins.json). The Rust twin is
    ``engram_paths::parse_env_pin``.

    VALUE rules (bash semantics for the supported subset):

    - ``"..."`` / ``'...'``: the quoted content. Inside double quotes ``$``, a
      backtick or a backslash is unsupported, so no escapes are interpreted.
    - Unquoted: up to the first space/tab; ``#`` is literal inside a word
      (``-pin#x``) and starts a comment only after blanks (``-pin # c``).
    - Unsupported: command substitution, ``$``-expansion, backslashes, unterminated
      quotes, quote concatenation, ``; & | < > ( ) { ~``, control characters (so a
      CRLF file), and extra words after the value (``X=a b`` runs ``b`` in bash
      and sets nothing). ``{`` is refused even where bash would keep it literal
      (bare ``X=-a{b}``) because under ``export`` it brace-expands.
    """
    pin = None
    for number, line in enumerate(text.split("\n"), 1):
        try:
            assignment = _env_line(line)
        except ValueError as why:
            return None, f"line {number}: {why}"
        if assignment and assignment[0] == _PIN_VAR:
            pin = assignment[1] or None
    return pin, None


def pinned_slug(engram_bin=None):
    """The ``CLAUDE_MEMORY_SLUG`` pin in ``<engram_bin>/engram.env``, or None.

    Reads the FILE only, never the process environment: the pipeline sets
    ``CLAUDE_MEMORY_SLUG`` per store during a run, and that must not be mistaken
    for the operator's pin. Parsing follows ``parse_env_pin`` (a strict allow-list
    grammar for the whole file: last assignment wins, quotes, trailing comments); a
    file with any line outside the grammar means no pin, with one warning on stderr.
    ``engram_bin`` defaults to ``$ENGRAM_BIN`` or ``~/.claude``. The value is returned as written
    (not validated): callers that join it onto a path check ``is_store_component``.
    """
    global _pin_warned
    base = Path(engram_bin or os.environ.get("ENGRAM_BIN") or (Path.home() / ".claude"))
    path = base / "engram.env"
    try:
        raw = path.read_bytes()
    except OSError:
        return None
    try:
        slug, problem = parse_env_pin(raw.decode("utf-8"))
    except UnicodeDecodeError:
        slug, problem = None, "not UTF-8"
    if problem and not _pin_warned:
        _pin_warned = True
        print(f"engram: ignoring {_PIN_VAR} in {path}: {problem} (treated as no pin)", file=sys.stderr)
    return slug


def tenant_of_slug(slug: str, cfg=None):
    """Which tenant owns ``slug``, or None."""
    cfg = _cfg(cfg)
    for name, entry in _tenants(cfg).items():
        owned = [str(s).strip() for s in ((entry or {}).get("slugs") or [])]
        if (slug or "").strip() in owned:
            return name
    return None


def nearest_store_slug(directory, cfg=None, store_root=None):
    """The slug of the deepest directory at or above ``directory`` holding a
    store this install knows, or None.

    Mirrors ``engram_tenant::nearest_store_dir`` (Rust), which the Codex recall
    hook and MCP server use under ``--nearest-store``; harvest has to route a
    Codex session to the same store recall reads it from. "Known" is a slug a
    tenant claims, or, with no tenants configured, a store directory that exists
    under ``store_root`` (default: the engram home's ``projects/``).

    ``directory`` itself may match any store; an ANCESTOR never matches when it
    is ``$HOME`` or a single-component path (``/root``, ``/tmp``) — those are
    catch-alls that would adopt every unclaimed project beneath them. The
    filesystem root is never a candidate.
    """
    cfg = _cfg(cfg)
    tenants = _tenants(cfg)
    if store_root is None:
        home = os.environ.get("ENGRAM_BIN") or str(Path.home() / ".claude")
        store_root = Path(home) / "projects"
    user_home = Path(os.environ.get("HOME") or "/")
    path = Path(directory)
    for depth, ancestor in enumerate((path, *path.parents)):
        if ancestor.parent == ancestor:
            break
        if depth and (len(ancestor.parts) - 1 < 2 or ancestor == user_home):
            continue
        slug = str(ancestor).replace("/", "-")
        if tenants:
            if tenant_of_slug(slug, cfg):
                return slug
        elif (Path(store_root) / slug / "memory").is_dir():
            return slug
    return None
