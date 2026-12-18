#!/usr/bin/env python3
"""memory_distill_verified.py — distillation with GUARANTEED hard-fact coverage.

Lessons learned (2026-05-30, iterating live):
  * gpt-oss:20b with a SIMPLE prompt -> complete, readable umbrella, but it
    SILENTLY DROPS dense hard facts (ports, paths, ENV_VARS, hashes, decimals)
    and "do NOT / never" caveats.
  * Nagging the model with a big MUST-PRESERVE checklist BACKFIRES: the extra
    instructions make it reason until it exhausts num_predict and emits an EMPTY
    response (cov=0%, done=length, ~983s wasted). More prompting = worse.

So the logic that actually works is HYBRID (completeness is mechanical, the model
only owns prose):
  1. LLM writes the readable narrative with the proven simple prompt.
  2. Code deterministically EXTRACTS hard facts from the sources (regex - these
     are exactly the droppable token classes).
  3. Code MEASURES which the LLM reproduced verbatim (natural coverage = the
     LLM-quality metric we iterate on).
  4. Code GUARANTEES completeness: any missing hard fact / caveat is appended
     verbatim, with its source file + line, in a "## Reference facts" section.
     Final coverage is ~1.0 BY CONSTRUCTION - never dependent on the model.
  5. Self-verify hallucination: flag output tokens of fact-classes that do NOT
     appear in any source (possible invention) for human review.

Output is a draft + JSON report; nothing is applied.

Usage: memory_distill_verified.py <cluster_key> <note1.md> <note2.md> ...
"""
from __future__ import annotations
import os
import json, re, sys, time, urllib.request
from pathlib import Path

sys.path.insert(0, str(Path.home() / ".claude"))
sys.path.insert(0, str(Path(__file__).resolve().parent))   # find engram_secrets in-repo too
import memory_ai
import engram_secrets
try:
    import engram_llm_audit as _audit
except Exception:  # pragma: no cover - auditing is never fatal
    _audit = None

MEM = Path.home() / ".claude" / "projects" / (os.environ.get("CLAUDE_MEMORY_SLUG") or str(Path.home()).replace("/", "-")) / "memory"

FACT_PATTERNS = [
    (r"(?<![\w.]):\d{2,5}\b", "port"),
    (r"\bporta?\s+\d{2,5}\b", "port"),                              # "port 3110" / "porta 3110"
    (r"\b\d{1,3}(?:\.\d{1,3}){3}\b", "ip"),
    # absolute or home-relative path with 2+ segments, any root (/mnt, /srv, /daemon, ~/ops, $HOME/...).
    # Not inside a URL or a word: "https://x/y", "N/A" and "24/7" never start a match.
    (r"(?<![\w/.~$])(?:~|\$HOME)?/[\w.\-]+(?:/[\w.\-]+)+/?", "path"),
    (r"\b[A-Z][A-Z0-9]{2,}(?:_[A-Z0-9]+)+\b", "env"),
    (r"\bcommit\s+`?[0-9a-f]{7,40}`?", "commit"),                  # only hashes labelled 'commit'
    # short hex ref (git sha, image digest prefix): needs a letter AND a digit, not part of a
    # hyphenated id (UUID). 32+ hex never gets here: engram_secrets masks it first.
    (r"(?<![\w-])(?=[0-9a-f]*[a-f])(?=[0-9a-f]*\d)[0-9a-f]{7,31}(?![\w-])", "hash"),
    (r"\b[\w\-]+\.(?:py|ts|tsx|js|jsx|mjs|rs|go|sql|toml|yaml|yml|json|env|sh|service|timer|conf|md|dart)\b", "file"),
    # decimals ONLY when carrying a unit/threshold meaning (sats, BTC, version,
    # =0.01, x.y.z handled by ip). bare balances/amounts like 282.63 are NOT durable.
    (r"\b\d+\.\d+\s*(?:BTC|L-BTC|sats?|USDt?|USDC)\b", "amount"),
    (r"(?:THRESHOLD|=|version|toolchain|pinned to)\s*`?\d+\.\d+`?", "threshold"),
    # what a note marks as code: a flag, a command, a class, an image tag, an error string. The
    # author marked it verbatim, so it is kept verbatim. Spans over 80 chars are sentences and stay
    # prose. (The pattern takes ANY length so backticks pair up correctly; the cap is applied below.)
    (r"`([^`\n]+)`", "code"),
]
# Kinds whose token IS the fact: a flag, a ref or an identifier is only conveyed by the exact
# string, as a whole word ("--keep" is not "keep" in the prose, ENGRAM_URL is not ENGRAM_URL_FALLBACK).
VERBATIM_KINDS = {"code", "hash", "env", "carried"}
# A public value's stand-in («v1», «v2»...): what the model sees instead of a txid, an address or a
# full hash. Self-delimiting («v1» is never inside «v10»). The letter is one no source uses in that
# shape, so a memory that talks about stand-ins can never be rewritten by the restore.
STAND_IN_LETTERS = "vwxyzjkq"
FACT_STOP = {"0.0", "1.0", "2.0", "3.0"}
# A memory file's own name is not a fact about the world: the model labels the umbrella's subsections
# with the source file names, and those files are quarantined after the merge.
MEMORY_FILE_RE = re.compile(r"^(?:user|feedback|project|reference)[_-][\w.-]*\.md$", re.I)
FENCE_RE = re.compile(r"^[ \t]*(`{3,}|~{3,})(.*)$")
# The model's own frontmatter: curate keeps only the body (it writes the umbrella's own name and
# description), so a token the model put there is not kept and must not count as present.
LEAD_FRONTMATTER_RE = re.compile(r"\A\s*(?:```[\w-]*[ \t]*\n)?---[ \t]*\n.*?\n---[ \t]*\n", re.S)
# Secrets / per-run cruft that distillation MUST DROP, never faithfully preserve.
# (Matches the security-mindset + no-secrets memories: client secrets, session
# ids, raw API keys, webhook secrets, long base64/hex blobs are not "facts".)
# Secret detection/redaction is centralized in engram_secrets (one shared,
# tested source across distill / embedding / index / stage-apply). Aggressive by
# design — masking a stray SHA/UUID from a draft is harmless; the high-precision
# write-block guard lives separately in memory_lib.sh.
SECRET_RE = engram_secrets.SECRET_RE

def looks_secret(line: str) -> bool:
    return engram_secrets.looks_secret(line)

def redact_secrets(text: str):
    """Mask secret-looking substrings so they never reach the LLM prompt (which
    may be a REMOTE backend), the appendix, or the written draft. Returns
    (text, n_masked)."""
    return engram_secrets.redact(text)

# A previously auto-generated "## Reference facts (verbatim — auto-preserved …)"
# trailer must not be re-fed to the model (it bloats the prompt and accretes across
# passes). We strip it from the LLM INPUT, but still extract the checklist from the
# FULL body so any fact that lives only in the trailer is still preserved.
PRIOR_APPENDIX_RE = re.compile(r"\n#+\s*Reference facts \(verbatim.*\Z",
                               re.DOTALL | re.IGNORECASE)

def strip_prior_appendix(text: str) -> str:
    return PRIOR_APPENDIX_RE.sub("\n", text)

# An earlier appendix's scaffolding (headers, notes, <details> wrappers) and the source tag each
# entry carries: "(from x.md)", "(path, from x.md)", and the " — " that used to follow it.
_APPX_SCAFFOLD_RE = re.compile(r"^(?:#+\s|_Hard facts/caveats|_Full sources kept|</?details)")
_APPX_TAG_RE = re.compile(r"\s*\((?:\w+, )?from (?:[\w.\-]+\.md|\?)\)(?:\s*—|\s*$)")

def prior_appendix_lines(text: str) -> list:
    """The entries of an earlier merge's appendix as plain lines: no bullet, no source tag, no
    headers. Merging an umbrella again keeps their facts, but used to restate them WITH their old
    tag (one more "(from x.md)" per generation) or nest the whole old entry inside the new one."""
    m = PRIOR_APPENDIX_RE.search(text or "")
    out = []
    for ln in (m.group(0) if m else "").splitlines():
        ln = ln.strip()
        if not ln or _APPX_SCAFFOLD_RE.match(ln):
            continue
        ln = _APPX_TAG_RE.sub("", re.sub(r"^[-*+]\s+", "", ln)).strip()
        if ln:
            out.append(ln)
    return out

def fact_present(disp: str, kind: str, hay: str, hay_norm: str) -> bool:
    """True if a fact is already conveyed by the prose, tolerant of formatting.
    The old `formatted-token in prose` substring check produced false 'missing'
    (e.g. fact `port 3110` never matches prose `:3110`), which re-appended facts the
    prose already stated — the accretion this dedup fixes."""
    d = disp.lower()
    if kind in VERBATIM_KINDS:
        return _has(disp, kind, hay)
    if d in hay:
        return True
    if kind == "port":
        num = re.sub(r"\D", "", d)
        return bool(num) and re.search(rf"(?<!\d){num}(?!\d)", hay) is not None
    dn = re.sub(r"[^a-z0-9]", "", d)        # separator-insensitive (paths/files)
    return len(dn) >= 4 and dn in hay_norm

def _wraps_markdown(info: str, block: list) -> bool:
    """A fenced block holding a markdown document, not code: tagged markdown/md, or untagged with a
    leading --- head that has a top-level name:/description: (a YAML file tagged yaml, or one whose
    head is plain config, is code)."""
    if info in ("markdown", "md"):
        return True
    if info or not block or block[0].strip() != "---":
        return False
    for b in block[1:]:
        if b.strip() == "---":
            return False
        if re.match(r"(?:name|description):", b):
            return True
    return False

def fenced_lines(text: str) -> list:
    """Lines inside fenced code blocks. A closer uses the opener's character, at least as long, with
    no info string; an unclosed fence contributes nothing; a block that wraps a markdown document
    (info string markdown/md, or a first line of ---) is not code."""
    out, fence, info, block = [], None, "", []
    for ln in (text or "").splitlines():
        m = FENCE_RE.match(ln)
        if fence is None:
            if m:
                fence, info, block = m.group(1), m.group(2).strip().lower(), []
        elif m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence) and not m.group(2).strip():
            if not _wraps_markdown(info, block):
                out += [b for b in block if not FENCE_RE.match(b)]
            fence = None
        else:
            block.append(ln)
    return out

def _only_labels(tok: str, text: str) -> bool:
    """Every line holding `tok` is just a label naming it ("### x.md", "**x.md**"): how the model
    titles a source note's subsection, not a reference to keep."""
    lines = [ln.strip() for ln in text.splitlines() if tok in ln]
    return bool(lines) and all(re.fullmatch(rf"[#*_\s]*{re.escape(tok)}[*_:\s]*", ln) for ln in lines)

def _whole_caveat(ln: str) -> bool:
    """The caveat split keeps this line whole, so it can stay a caveat. A line that only CONTAINS a
    rule ("stop electrs; never stop elementsd first") would lose its other part to the split."""
    return caveats(ln) == [" ".join(ln.split()).lstrip("-*# ").strip()]

def _has(disp: str, kind: str, hay: str) -> bool:
    """`disp` occurs in the lowercased `hay`. A verbatim kind only as a whole token: a letter, digit,
    _ or - on either side means a longer identifier or flag (ENGRAM_URL_FALLBACK, --keep-alive)."""
    d = disp.lower()
    if kind in VERBATIM_KINDS:
        return re.search(rf"(?<![\w-]){re.escape(d)}(?![\w-])", hay) is not None
    return d in hay

def extract_facts(text: str):
    seen = {}
    for pat, kind in FACT_PATTERNS:
        for m in re.finditer(pat, text):
            tok = (m.group(1) if m.re.groups else m.group(0)).strip()
            if kind != "code":
                tok = tok.rstrip(".,;:)")
            elif len(tok) > 80:
                continue
            norm = tok.lower()
            # a masked secret is not a fact: never list the placeholder as something to keep
            if len(norm) < 3 or norm in FACT_STOP or "«redacted" in norm:
                continue
            if kind == "file" and (MEMORY_FILE_RE.match(tok) or _only_labels(tok, text)):
                continue
            # find the line for a secrecy check so we never appendix a secret.
            # Any fact whose source line looks like a secret is dropped (not just
            # commit hashes) — a port/path/env sharing a line with a credential
            # must not carry that credential into the umbrella note.
            line = next((ln for ln in text.splitlines() if tok in ln), "")
            if line and looks_secret(line):
                continue
            seen.setdefault(norm, (tok, kind))
    # A fenced block is code line by line: that is where commands live, and none of the patterns
    # above sees a command with no path, env var or file in it.
    for ln in fenced_lines(text):
        tok = ln.strip(); norm = tok.lower()
        if (3 <= len(tok) <= 200 and re.search(r"[A-Za-z0-9]", tok)   # not a bare --- or ```
                and "«redacted" not in norm and not looks_secret(tok)):
            seen.setdefault(norm, (tok, "code"))
    return seen

CAVEAT_TRIGGER = re.compile(r"(?i)\b(do not|don'?t|never|must not|not viable|banned|do NOT)\b")

def caveats(text: str):
    """Sentence-level caveat extraction. The old line-level version missed rules
    buried inside long bullets (e.g. 'DO NOT pursue SIDESHIFT_PROXY' inside a
    1500-char paragraph). Split into sentences and keep the ones with a caveat
    trigger, trimmed to the surrounding clause."""
    out = []
    # a fence line is a paragraph break, never part of a sentence (it used to end up in the rule:
    # "never stop elementsd first ```", which no restated line contains, so it was written twice)
    text = "\n".join("" if FENCE_RE.match(ln) else ln for ln in (text or "").splitlines())
    # normalize whitespace per paragraph, then split on sentence boundaries
    for para in re.split(r"\n\s*\n", text):
        flat = " ".join(para.split())
        for sent in re.split(r"(?<=[.!?])\s+|→|;", flat):
            sent = sent.strip().lstrip("-*# ").strip()
            if CAVEAT_TRIGGER.search(sent) and 8 <= len(sent) <= 300 and not looks_secret(sent):
                out.append(sent)
    # dedupe preserving order
    seen = set(); uniq = []
    for c in out:
        k = c.lower()
        if k not in seen:
            seen.add(k); uniq.append(c)
    return uniq

SIMPLE_PROMPT = (
    "You are distilling a cluster of one person's memory notes into ONE durable "
    "umbrella note. Preserve frontmatter conventions (name/description/type) and the "
    "**Why:** / **How to apply:** structure. Produce a tight class-level body with short "
    "labeled subsections, one per source note. Keep concrete facts (ports, paths, env "
    "vars, commands). Do NOT invent facts. Output ONLY the merged memory.\n\n")

def ollama_stream(prompt, cfg):
    # Honor the configured backend. On backend=claude (no GPU box — e.g. testserver)
    # there is no local Ollama to stream from; route the SAME prompt through the
    # backend-aware provider (single-shot `claude -p`) and return the (text, done,
    # elapsed) contract the caller expects. Only backend=ollama streams natively below.
    import engram_llm
    if engram_llm.backend(cfg) != "ollama":
        _t0 = time.time()
        out = engram_llm.generate(prompt, "distill", cfg)
        return out, "stop", time.time() - _t0
    host = memory_ai.ollama_host(cfg); model = memory_ai.expert_model("distill", cfg)
    oc = cfg.get("ollama", {})
    body = json.dumps({"model": model, "prompt": prompt, "stream": True,
        "think": False, "reasoning_effort": oc.get("reasoning_effort", "low"),
        "options": {"temperature": 0.1, "num_ctx": int(oc.get("num_ctx", 16384)),
                    "num_predict": int(oc.get("num_predict", 8000))}}).encode()
    req = urllib.request.Request(f"{host}/api/generate", data=body,
                                 headers={"Content-Type": "application/json"})
    parts = []; done = None; t0 = time.time()
    # Native streaming bypasses engram_llm's backends, so audit the call here too.
    call_id = _audit.new_call_id() if _audit else ""
    try:
        with urllib.request.urlopen(req, timeout=int(oc.get("timeout_seconds", 1200))) as r:
            for line in r:
                line = line.strip()
                if not line:
                    continue
                try:
                    c = json.loads(line)
                except Exception:
                    continue
                if c.get("response"):
                    parts.append(c["response"])
                if c.get("done"):
                    done = c.get("done_reason")
    except Exception as exc:
        if _audit is not None:
            try:
                _audit.record(src="engram_llm", kind="generation", call_id=call_id, attempt=1,
                              backend="ollama", endpoint=host, model=model, role="distill",
                              chars=len(prompt or ""), digest=_audit.digest(prompt or ""),
                              ms=int((time.time() - t0) * 1000), outcome="error",
                              detail=f"{type(exc).__name__}:{getattr(exc, 'code', '') or ''}".rstrip(":"))
            except Exception:
                pass
        raise
    if _audit is not None:
        try:
            _audit.record(src="engram_llm", kind="generation", call_id=call_id, attempt=1,
                          backend="ollama", endpoint=host, model=model, role="distill",
                          chars=len(prompt or ""), digest=_audit.digest(prompt or ""),
                          ms=int((time.time() - t0) * 1000),
                          outcome="ok" if parts else "empty", detail=str(done or ""))
        except Exception:
            pass
    return "".join(parts), done, time.time() - t0

def distill_cluster(key, files, cfg=None, verbose=False, preserve_sources=None):
    """Distill a cluster -> (final_draft_text, report_dict). Importable by
    memory_distill.py / the fixation cron so the verified pipeline is the default.
    final_fact_coverage is ~1.0 by construction (missing facts appended verbatim)."""
    cfg = cfg or memory_ai.load()
    members_text = ""
    facts = {}; fact_src = {}; all_caveats = []
    carried, carried_cav = set(), set()   # read back from an earlier merge's appendix
    sources = {}          # f -> redacted body (for add-only preservation + sentence coverage)
    n_redacted = 0
    # PUBLIC values (txid, address, full hash: long hex/base64 that is not a credential) would be
    # masked by the redaction below and lost to the umbrella. Each becomes a stable stand-in «vN»
    # first: the model, the checklist and the appendix only ever see the stand-in, and the final
    # document gets the original back. Only values that were in the sources are restored.
    # Which values are public is decided over the whole cluster by an allowlist of shapes
    # (engram_secrets.classify_values); everything else masked stays masked.
    raws = {f: (MEM / f).read_text(errors="ignore") for f in files}
    public, _held = engram_secrets.classify_values(list(raws.values()))
    letter = next((c for c in STAND_IN_LETTERS
                   if not any(re.search(rf"«{c}\d+»", t) for t in raws.values())), None)
    if letter is None:
        public = set()                         # no safe stand-in: mask them, as before
    token_re = re.compile(rf"«{letter}\d+»") if letter else None
    values = {}           # original value -> stand-in

    def stand_in(v):
        return values.setdefault(v, f"«{letter}{len(values) + 1}»")
    for f in files:
        # one pass over the scanner's match spans: public -> stand-in, anything else -> masked
        body, n = engram_secrets.swap_values(raws[f], public, stand_in)
        n_redacted += n
        prose = strip_prior_appendix(body)
        sources[f] = prose
        # Feed the model the prose WITHOUT any prior auto-appendix (no re-parroting,
        # no accretion). The preservation checklist covers that appendix too, read as plain
        # lines, one paragraph each (its tags and headers are not facts or caveats).
        # Body is already secret-redacted, so nothing secret reaches the prompt,
        # the fact/caveat checklist, the appendix source-lines, or the draft.
        members_text += f"### {f}\n{prose}\n\n---\n\n"
        prior = prior_appendix_lines(body)
        carried.update((f, ln) for ln in prior)
        carried_cav.update((c, f) for c in caveats("\n\n".join(prior)))
        keep = prose + "\n\n" + "\n\n".join(prior)
        # Each carried line is itself a verbatim fact: the rule that found its tokens the first
        # time (a fence, backticks) is gone once it was restated, and the model never sees it.
        # Its own tokens fold into it below (same source line). A line that is one whole caveat
        # stays a caveat.
        for ln in prior:
            if not CAVEAT_TRIGGER.search(ln) or not _whole_caveat(ln):
                facts.setdefault(ln.lower(), (ln, "carried"))
                fact_src.setdefault(ln.lower(), (f, ln))
        for norm, (disp, kind) in extract_facts(keep).items():
            facts.setdefault(norm, (disp, kind))
            if norm not in fact_src:
                lines = keep.splitlines()
                src = (next((ln for ln in lines if _has(disp, kind, ln.lower())), None)
                       or next((ln for ln in lines if disp.lower() in ln.lower()), None))
                if src is not None:
                    fact_src[norm] = (f, src.strip())
        # each stand-in is a verbatim fact: if the model drops it, its line goes to the appendix
        for tok in sorted(set(token_re.findall(keep))) if token_re else []:
            facts.setdefault(tok, (tok, "value"))
            if tok not in fact_src:
                fact_src[tok] = (f, next(ln.strip() for ln in keep.splitlines() if tok in ln))
        all_caveats += [(c, f) for c in caveats(keep)]
    if verbose:
        print(f"[{key}] {len(files)} notes · {len(facts)} hard facts · {len(all_caveats)} caveat lines", flush=True)

    out = ""; done = None
    for attempt in range(1, 3):
        out, done, dt = ollama_stream(SIMPLE_PROMPT + f"SOURCE NOTES ({key}_*):\n\n{members_text}", cfg)
        if verbose:
            print(f"  gen attempt {attempt}: chars={len(out)} done={done} wall={dt:.0f}s", flush=True)
        if out.strip():
            break

    out_low = LEAD_FRONTMATTER_RE.sub("", out, count=1).lower()
    out_norm = re.sub(r"[^a-z0-9]", "", out_low)
    present = {n for n, (disp, kind) in facts.items()
              if fact_present(disp, kind, out_low, out_norm)}
    missing = [n for n in facts if n not in present]
    natural_cov = len(present) / max(1, len(facts))
    # One entry per token on a long line: a missing path inside a missing command from the SAME
    # line is listed once, by the command. Across lines both stay: each carries its own statement.
    missing = [n for n in missing
               if not any(n != m and n in m and fact_src.get(n) == fact_src.get(m) for m in missing)]
    present_cav = [c for c, _ in all_caveats if c.lower() in out_low]
    missing_cav = [(c, f) for c, f in all_caveats if c.lower() not in out_low]

    src_low = members_text.lower()
    invented = [disp for norm, (disp, _) in extract_facts(out).items() if norm not in src_low]

    def unmask(t: str) -> str:
        for v, tok in values.items():
            t = t.replace(tok, v)
        return t

    appendix = ""
    fresh_chars = carried_chars = 0
    if missing or missing_cav:
        # A short source line is restated ONCE and carries all its missing tokens verbatim (it
        # used to be repeated as context under every token it held). A long or secret-looking
        # line gives way to one entry per token. Each entry is marked CARRIED when it comes from
        # an earlier appendix: the model never saw those, so they are not this rewrite's loss.
        hard, restated = [], []                 # (entry, carried?); (file, line) each once
        for n in sorted(missing, key=lambda n: facts[n][1]):
            disp, kind = facts[n]; src = fact_src.get(n, ("?", ""))
            if kind == "carried" or (src[1] and len(src[1]) <= 160 and not looks_secret(src[1])):
                if src not in restated:
                    restated.append(src)
            else:
                hard.append((f"- `{disp}` ({kind}, from {src[0]})\n", src in carried))
        # The regex is bound outside the f-string: Python < 3.12 refuses a backslash inside
        # an f-string expression, and this box's python3 (EL9) is 3.9.
        bullet = re.compile(r'^[-*+]\s+')
        hard += [(f"- {bullet.sub('', ln)} (from {f})\n", (f, ln) in carried) for f, ln in restated]
        # a caveat already inside a restated line is not written twice
        missing_cav = [(c, f) for c, f in missing_cav
                       if not any(c.lower() in ln.lower() for _, ln in restated)]
        cav = [(f"- {c} (from {f})\n", (c, f) in carried_cav) for c, f in missing_cav]
        appendix = "\n\n## Reference facts (verbatim — auto-preserved from sources)\n"
        appendix += "_Hard facts/caveats from the source notes that the prose above did not restate. Kept here so nothing is lost._\n\n"
        if hard:
            appendix += "### Hard facts\n" + "".join(e for e, _ in hard)
        if cav:
            appendix += "\n### Caveats / rules\n" + "".join(e for e, _ in cav)
        fresh_chars = sum(len(unmask(e)) for e, c in hard + cav if not c)    # sizes as written
        carried_chars = sum(len(unmask(e)) for e, c in hard + cav if c)
    appendix_chars = len(unmask(appendix))

    # ADD-ONLY preservation (C8). final_fact_coverage only proves REGEX TOKEN
    # CLASSES (ports/IPs/paths/env/…) survived — normal PROSE facts can be dropped
    # while it still reads 1.0. So it must NEVER be the sole authorization for a
    # destructive merge/delete. Two guards:
    #  1. sentence_coverage — an HONEST metric: fraction of source sentences whose
    #     content is represented in the draft. Exposes prose loss the token metric hides.
    #  2. preserve_sources — when on (MEMORY_DISTILL_PRESERVE_SOURCES=1, or passed
    #     explicitly by an automated merge), append every source body verbatim so the
    #     merge is LOSSLESS by construction and safe to auto-apply.
    def _sentences(t):
        out_s = []
        for para in re.split(r"\n\s*\n", t):
            for s in re.split(r"(?<=[.!?])\s+|\n[-*]\s+", " ".join(para.split())):
                s = s.strip().lstrip("-*# ").strip()
                if len(s) >= 25:
                    out_s.append(s)
        return out_s
    src_sentences = [s for b in sources.values() for s in _sentences(b)]
    def _norm(s): return re.sub(r"[^a-z0-9]", "", s.lower())
    draft_norm_probe = _norm(out)
    covered_sent = sum(1 for s in src_sentences
                       if _norm(s)[:60] and _norm(s)[:60] in draft_norm_probe)
    sentence_cov = covered_sent / max(1, len(src_sentences))

    if preserve_sources is None:
        preserve_sources = os.environ.get("MEMORY_DISTILL_PRESERVE_SOURCES", "0") == "1"
    if preserve_sources:
        appendix += ("\n\n## Original source notes (verbatim — auto-preserved)\n"
                     "_Full sources kept so this merge is lossless; safe to remove the "
                     "source files. Collapse when reviewed._\n")
        for f, b in sources.items():
            appendix += f"\n<details><summary>{f}</summary>\n\n{b.strip()}\n\n</details>\n"

    # Defense-in-depth: mask anything secret-looking the model may have echoed
    # back before the draft is written/applied.
    final, n_final = redact_secrets(out.rstrip() + appendix + "\n")
    n_redacted += n_final
    final_low = final.lower()
    final_norm = re.sub(r"[^a-z0-9]", "", final_low)
    final_cov = len([n for n, (disp, kind) in facts.items()
                     if fact_present(disp, kind, final_low, final_norm)]) / max(1, len(facts))
    # stand-ins back to the originals, AFTER the final redaction (which would mask them again)
    final = unmask(final)
    report = {
        "cluster": key, "notes": files,
        "hard_facts": len(facts), "caveats": len(all_caveats),
        "natural_fact_coverage": round(natural_cov, 4),
        "natural_caveat_coverage": round(len(present_cav) / max(1, len(all_caveats)), 4),
        "final_fact_coverage": round(final_cov, 4),
        "sentence_coverage": round(sentence_cov, 4),   # HONEST prose metric; token coverage hides prose loss
        "source_sentences": len(src_sentences),
        "sources_preserved": bool(preserve_sources),
        "appendix_facts": len(missing), "appendix_caveats": len(missing_cav),
        # the curate gate reads FRESH: entries restated because THIS rewrite dropped them
        "appendix_chars": appendix_chars, "appendix_fresh_chars": fresh_chars,
        "appendix_carried_chars": carried_chars,
        "possible_hallucinations": invented,
        "secrets_redacted": n_redacted, "public_values_restored": len(values),
        "draft_chars": len(final), "gen_done": done,
        "gen_empty": not out.strip(),          # the model returned nothing: not a judgment on the cluster
    }
    return final, report


def main():
    if len(sys.argv) < 3:
        print("usage: memory_distill_verified.py <cluster_key> <note.md> ...", file=sys.stderr)
        sys.exit(2)
    key = sys.argv[1]; files = sys.argv[2:]
    final, report = distill_cluster(key, files, verbose=True)
    draft = Path.cwd() / f"{key}.draft.md"
    draft.write_text(final)
    report["draft_path"] = str(draft)
    print("REPORT " + json.dumps(report), flush=True)

if __name__ == "__main__":
    main()
