"""Commit Gate: does the message match the diff, and does the diff carry credentials or debug leftovers?

Rebuilt from jev-commit (valentynkit/jev-commit, MIT): code owns counting, patterns, thresholds and the decision; the
decision plane owns two semantic judgments only. The credential belt (high-precision patterns that block, high-recall
ones that only report), the lockfile/generated/binary degradation, and the labelled corpus in evals/commit come from
that project (see docs/provenance). Differences by design: debug leftovers are decided by deterministic patterns, not
a model; the semantic questions are chunked to Ollaya's measured window (plane.room) with a hard cap on calls per
commit; and a credential block is a deterministic security decision that no model answer can lower.

Fail-safe: every semantic path fails open (a commit is never blocked because the plane was down); only a credential
shape found by the belt blocks, and `# intentocracy: allow` on the line is the explicit override.
"""
import fnmatch
import math
import re

from . import plane
from .plane import Preset, noul

ALLOW_MARK = "intentocracy: allow"
MAX_SECRET_LINES = 12              # candidate lines judged per commit
MAX_CHUNKS = 6                     # decision calls per commit are bounded; the rest is reported as uncovered
FILE_CAP = 3000                    # chars of one file's hunks that may reach a decision call
DEGRADED = re.compile(r"(?:^|/)(?:package-lock\.json|yarn\.lock|pnpm-lock\.yaml|uv\.lock|poetry\.lock|Cargo\.lock|Gemfile\.lock|"
                      r"go\.sum|composer\.lock|Package\.resolved)$|\.min\.(?:js|css)$|(?:^|/)(?:dist|build|node_modules|vendor|"
                      r"__pycache__|\.next|DerivedData)/|\.(?:svg|snap|map|lock)$")

CONSISTENCY = plane.register(Preset("commit-consistency", "2", {
    "message_matches_diff": noul(
        "Is every claim in `message` about the files in `hunks` visible in those hunks?",
        "each claim can be pointed at in these hunks (a chunk with no claimed file counts as true)",
        "a claim about a file in `hunks` is not supported, or a path the message names is not in `files`"),
    "scope_creep": noul(
        "Does the diff do work that `message` neither names nor implies?",
        "a path or the main change is something the message never mentions and that is not a mechanical consequence",
        "every path is named or follows mechanically (imports, renames, lockfiles, tests of the changed code)"),
}))
CREDENTIAL = plane.register(Preset("credential-shape", "1", {
    "real_credential": noul(
        "Does `line` write out a real credential someone could use (password, token, key, secret)?",
        "a complete value that looks issued or chosen for real use",
        "placeholder, example, dummy, test, masked, hashed, empty, or a reference to a secret stored elsewhere"),
}))
MATCH_BAD = 0.35        # P(message matches diff) at or below this is a contradiction (combined by min across chunks)
CRED_REAL = 0.7        # P(real credential) from which a recall-tier hit is called a suspected secret (blocks only enforced)
CREEP_BAD = 0.65        # P(scope creep) at or above this is unmentioned work (combined by max across chunks)

FILLER = re.compile(r"^\s*(?:wip|fix(?:es|ed)?|update[ds]?|stuff|changes?|misc|tmp|temp|test|asdf|\.+|commit|save|done|more|"
                    r"minor|cleanup|tweaks?|düzelt\w*|güncelle\w*|değişiklik\w*)\s*[.!]*\s*$", re.I)

# --- credential belt (patterns follow jev-commit's belt; anchored left so `risk-<20 chars>` is not an sk- key) ---------
LEFT = r"(?<![A-Za-z0-9])"
HIGH_PRECISION = [
    ("aws_access_key", re.compile(LEFT + r"AKIA[0-9A-Z]{16}")),
    ("github_pat", re.compile(LEFT + r"github_pat_[A-Za-z0-9_]{20,}")),
    ("github_token", re.compile(LEFT + r"gh[pousr]_[A-Za-z0-9]{20,}")),
    ("anthropic_key", re.compile(LEFT + r"sk-ant-[A-Za-z0-9_\-]{20,}")),
    ("openai_key", re.compile(LEFT + r"sk-[A-Za-z0-9]{20,}")),
    ("slack_token", re.compile(LEFT + r"xox[baprs]-[A-Za-z0-9-]{10,}")),
    ("google_api_key", re.compile(LEFT + r"AIza[0-9A-Za-z_\-]{35}")),
    ("gitlab_token", re.compile(LEFT + r"glpat-[\w-]{20}")),
    ("sendgrid_key", re.compile(LEFT + r"SG\.[\w-]{22}\.")),
    ("npm_token", re.compile(LEFT + r"npm_[A-Za-z0-9]{36}")),
    ("private_key", re.compile(r"-----BEGIN (RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----")),
    ("jwt", re.compile(LEFT + r"eyJ[\w-]{10,}\.eyJ")),
    ("url_credentials", re.compile(LEFT + r"\w[\w+.-]*://[^/\s:@]+:[^/\s:@]+@")),
]
HIGH_RECALL = [("config_credential", re.compile(  # `password = x`, `password: x` and the space-separated rc/conf form `password x`
    r"""(?i)\b(?:pass(?:word|wd)?|secret|token|api[_-]?key|bindpw|credentials?)s?\b\s*(?:[:=]|\s)\s*["']?(?P<value>(?=\S*[\d_\-/+=@!#$%^&*])\S{8,})"""))]
ENTROPY_RUN = re.compile(r"[A-Za-z0-9+/=_-]{32,}")
ENTROPY_MIN = 4.0
PLACEHOLDER_WORDS = ("example", "placeholder", "dummy", "changeme", "redacted", "sample", "fake", "your_", "xxxx",
                     "test-value", "user:password", "user:pass", "username:password", "<", "${", "$(")
PLACEHOLDER_SHAPES = [re.compile(r"^[xX*]+$"), re.compile(r"^<[^>]*>$"), re.compile(r"^\$\{[^}]*\}$"), re.compile(r"^\$[A-Z_][A-Z0-9_]*$")]

DEBUG = [  # deterministic: (kind, regex over an ADDED line, only these extensions or None)
    ("debugger", re.compile(r"^\s*(?:debugger;?|breakpoint\(\)|import i?pdb|(?:i?pdb|pudb)\.set_trace\(\)|binding\.pry|byebug)\s*$"), None),
    ("print_trace", re.compile(r"""^\s*(?:print\(\s*["'](?:HERE|DEBUG|XXX|FOO|wtf|\*{2,}|-{3,}|>{2,})|console\.(?:log|debug)\(\s*["'`](?:HERE|DEBUG|XXX|wtf|\*{2,}))""", re.I), None),
    ("skipped_test", re.compile(r"@pytest\.mark\.skip\b|\b(?:it|test|describe)\.(?:only|skip)\(|\bxit\(|\bxdescribe\(|@unittest\.skip\b|#\[ignore\]"), None),
    ("remove_marker", re.compile(r"(?i)\b(?:todo|fixme|xxx)\b[^\n]{0,40}\b(?:remove|delete|revert)\b[^\n]{0,20}\b(?:before|later|me)\b|remove (?:me|this) before"), None),
    ("hardcoded_localhost", re.compile(r"""["'`]https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0)(?::\d+)?[^"'`]*["'`]"""), {".py", ".js", ".ts", ".tsx", ".jsx", ".swift", ".go", ".rb", ".java", ".kt", ".rs"}),
]


def shannon(text: str) -> float:
    if not text:
        return 0.0
    counts: dict[str, int] = {}
    for ch in text:
        counts[ch] = counts.get(ch, 0) + 1
    n = len(text)
    return -sum(c / n * math.log2(c / n) for c in counts.values())


def is_placeholder(value: str) -> bool:
    low = value.lower()
    return any(w in low for w in PLACEHOLDER_WORDS) or any(s.match(value.strip("\"'`,;")) for s in PLACEHOLDER_SHAPES)


def parse_patch(patch: str) -> list[dict]:
    """[{path, added, removed, binary, hunks:[text]}] in git's order."""
    files, cur, in_hunk = [], None, False
    for line in patch.splitlines():
        if line.startswith("diff --git "):
            m = re.match(r"diff --git a/(.*?) b/(.*)$", line)
            cur = {"path": m.group(2) if m else None, "added": 0, "removed": 0, "binary": False, "hunks": []}
            files.append(cur)
            in_hunk = False
        elif cur is None:
            continue
        elif line.startswith("+++ "):
            if line[4:] != "/dev/null":
                cur["path"] = line[6:] if line.startswith("+++ b/") else line[4:]
        elif line.startswith(("Binary files ", "GIT binary patch")):
            cur["binary"] = True
        elif line.startswith("@@"):
            cur["hunks"].append([line])
            in_hunk = True
        elif in_hunk and cur["hunks"]:
            cur["hunks"][-1].append(line)
            cur["added"] += line.startswith("+")
            cur["removed"] += line.startswith("-")
    return [{**f, "hunks": ["\n".join(h) for h in f["hunks"]]} for f in files if f["path"]]


def prepare(patch: str) -> dict:
    """{files, hunks, all_hunks, omitted}: the judged diff degraded to fit; the belt always reads `all_hunks`."""
    parsed = parse_patch(patch)
    table, hunks, omitted, all_hunks = [], [], [], []
    for f in sorted(parsed, key=lambda x: x["path"]):
        table.append({"path": f["path"], "status": "M", "added": f["added"], "removed": f["removed"]})
        all_hunks += [{"path": f["path"], "text": t} for t in f["hunks"]]
        if f["binary"] or DEGRADED.search(f["path"]):
            omitted.append(f["path"])
            continue
        used = 0
        for t in f["hunks"]:
            if used + len(t) > FILE_CAP and used:
                break
            hunks.append({"path": f["path"], "text": t[: FILE_CAP]})
            used += len(t)
    return {"files": table, "hunks": hunks, "all_hunks": all_hunks, "omitted": omitted}


def added_lines(hunks):
    for h in hunks:
        for line in h["text"].splitlines():
            if line.startswith("+") and not line.startswith("+++ "):
                yield h["path"], line[1:]


def belt(all_hunks, exclude=()) -> list[dict]:
    """Credential-shaped values on ADDED lines. precision 'high' blocks; 'recall' only reports."""
    hits = []
    for path, line in added_lines(all_hunks):
        if any(fnmatch.fnmatch(path, p) for p in exclude) or ALLOW_MARK in line:
            continue
        for kind, pat in HIGH_PRECISION:
            m = pat.search(line)
            if m and not is_placeholder(m.group(0)) and not any(w in line.lower() for w in PLACEHOLDER_WORDS[:9]):
                hits.append({"kind": kind, "path": path, "precision": "high", "line": line.strip()[:100], "redacted": m.group(0)[:4] + "..."})
                break
        else:
            for kind, pat in HIGH_RECALL:
                m = pat.search(line)
                if m and not is_placeholder(m.group("value")):
                    hits.append({"kind": kind, "path": path, "precision": "recall", "line": line.strip()[:100], "redacted": m.group("value")[:4] + "..."})
                    break
            else:
                for run in ENTROPY_RUN.findall(line):
                    if shannon(run) >= ENTROPY_MIN and not is_placeholder(run):
                        hits.append({"kind": "high_entropy_string", "path": path, "precision": "recall", "line": line.strip()[:100], "redacted": run[:4] + "..."})
                        break
    return hits


CONFIGISH = {"", ".conf", ".cfg", ".ini", ".yml", ".yaml", ".toml", ".properties", ".env", ".xml", ".json", ".txt", ".htpasswd", ".rc", ".plist"}
TOKENISH = re.compile(r"(?<![\w$])(?=[\w.@+\-/]*[A-Za-z])(?=[\w.@+\-/]*\d)[\w.@+\-/]{8,}(?![\w])")
NOT_SECRET_SHAPE = re.compile(r"^(?:[0-9a-f]{32,}|\d+(?:\.\d+){1,3}|v?\d{4}-\d{2}-\d{2}\S*|https?://\S*|[\w.-]+@[\w.-]+\.\w+|\$\w+|[A-Z][A-Z0-9_]{5,})$")


def candidate_secret_lines(all_hunks, already: set) -> list[dict]:
    """Config-like files carry credentials in formats no pattern anticipates (`keystorePass="…"`, htpasswd, rc files): any
    added line with a password-shaped token (letters and digits mixed, 8+ chars, not a hash/URL/date/version) is a candidate.
    Candidates are only ever judged by the decision plane, never blocked on shape alone."""
    out = []
    for path, line in added_lines(all_hunks):
        ext = "." + path.rsplit(".", 1)[-1].lower() if "." in path.rsplit("/", 1)[-1] else ""
        if ext not in CONFIGISH or ALLOW_MARK in line or (path, line.strip()[:100]) in already:
            continue
        for m in TOKENISH.finditer(line):
            tok = m.group(0).strip("\"'")
            if not NOT_SECRET_SHAPE.match(tok) and not is_placeholder(tok):
                out.append({"kind": "config_candidate", "path": path, "precision": "recall", "line": line.strip()[:100],
                            "redacted": tok[:4] + "..."})
                break
    return out


def debug_leftovers(all_hunks) -> list[dict]:
    out = []
    for path, line in added_lines(all_hunks):
        if ALLOW_MARK in line:
            continue
        ext = "." + path.rsplit(".", 1)[-1] if "." in path else ""
        low = "/" + path.lower()
        if any(k in low for k in ("/examples/", "/example/", "/scripts/", "/debug", "/demo")):
            continue
        for kind, pat, exts in DEBUG:
            if (exts is None or ext in exts) and pat.search(line):
                out.append({"kind": kind, "path": path, "line": line.strip()[:100]})
                break
    return out


def chunk_states(message: str, prep: dict, budget_tokens: int | None = None) -> list[dict]:
    """Pack hunks into states that fit the decision window. The message rides every chunk (it is what is judged)."""
    budget_tokens = budget_tokens or plane.room(CONSISTENCY)
    msg = plane.fit(message.strip(), 60)
    files = []                      # the file list is context for every chunk: at most a third of the budget
    for f in prep["files"][:12]:
        files.append({"path": f["path"], "added": f["added"], "removed": f["removed"]})
        if plane.est_tokens({"message": msg, "files": files}) > budget_tokens // 3 and len(files) > 1:
            files.pop()
            break
    base = {"message": msg, "files": files}
    room = max(budget_tokens - plane.est_tokens({**base, "hunks": []}) - 24, 40)    # tokens one hunk entry may take
    chunks, cur = [], []
    for h in prep["hunks"]:
        entry = {"path": h["path"], "text": plane.fit(h["text"], room - plane.est_tokens(h["path"]) - 12, json=True)}
        if cur and plane.est_tokens({**base, "hunks": cur + [entry]}) > budget_tokens:
            chunks.append(cur)
            cur = []
        cur.append(entry)
    chunks.append(cur)
    return [{**base, "hunks": c} for c in chunks]


def evaluate(conn, pl: plane.DecisionPlane | None, *, message: str, patch: str, strict: bool = False, exclude=(),
             ref: tuple[str, str] | None = None, record: bool = True) -> dict:
    """The gate. verdict: block (credential belt) | warn (semantic or debug findings) | clean | degraded. Never raises."""
    mode = plane.mode(conn, "commit_gate")
    prep = prepare(patch)
    hits = belt(prep["all_hunks"], exclude)
    blocking = [h for h in hits if h["precision"] == "high"]
    debug = debug_leftovers(prep["all_hunks"])
    findings, semantic, decisions, covered = [], {}, [], 0
    filler = bool(FILLER.match(message or ""))
    if filler:
        findings.append({"kind": "filler_message", "detail": "the message makes no checkable claim"})
    for h in blocking:
        findings.append({"kind": f"credential:{h['kind']}", "detail": f"{h['path']}: {h['redacted']}", "blocking": True})
    for d in debug:
        findings.append({"kind": f"debug:{d['kind']}", "detail": f"{d['path']}: {d['line']}"})
    degraded = False
    if mode != "off" and not filler and prep["hunks"]:
        states = chunk_states(message, prep)[:MAX_CHUNKS]
        results = pl.ask_many(CONSISTENCY, states, subsystem="commit_gate", mode="live" if mode == "enforce" else "shadow",
                              ref=ref) if pl else [None] * len(states)
        got = [r for r in results if r is not None]
        covered = len(got)
        degraded = covered < len(states)
        if got:
            decisions = [r.decision_id for r in got]
            match = min(r["message_matches_diff"].p for r in got)
            creep = max(r["scope_creep"].p for r in got)
            semantic = {"message_matches_diff": round(match, 3), "scope_creep": round(creep, 3), "chunks_judged": covered,
                        "chunks_total": len(chunk_states(message, prep))}
            if match <= MATCH_BAD:
                findings.append({"kind": "message_contradicts_diff", "detail": f"P(message matches diff)={match:.2f}"})
            if creep >= CREEP_BAD:
                findings.append({"kind": "unmentioned_work", "detail": f"P(scope creep)={creep:.2f}"})
    recall = [h for h in hits if h["precision"] == "recall"]
    recall += candidate_secret_lines(prep["all_hunks"], {(h["path"], h["line"]) for h in recall})
    if mode != "off" and recall and pl:     # low-entropy config credentials: only a semantic judgment can tell them apart
        recall = recall[:MAX_SECRET_LINES]
        asked = pl.ask_many(CREDENTIAL, [{"path": h["path"], "line": plane.fit(h["line"], 40)} for h in recall],
                            subsystem="commit_gate", mode="live" if mode == "enforce" else "shadow", ref=ref)
        for h, d in zip(recall, asked):
            if d is not None and d["real_credential"].p >= CRED_REAL:
                decisions.append(d.decision_id)
                findings.append({"kind": f"credential_suspected:{h['kind']}", "detail": f"{h['path']}: {h['redacted']} "
                                 f"(P(real)={d['real_credential'].p:.2f})", "semantic_secret": True})
    semantic_findings = [f for f in findings if f["kind"] in ("message_contradicts_diff", "unmentioned_work")
                         or f.get("semantic_secret")]
    suspected = any(f.get("semantic_secret") for f in findings)
    blocked = bool(blocking) or (mode == "enforce" and (suspected or (strict and bool(semantic_findings))))
    verdict = "block" if blocked else ("warn" if findings else ("degraded" if degraded and not semantic else "clean"))
    out = {"verdict": verdict, "blocked": blocked, "findings": findings, "belt": hits, "semantic": semantic, "mode": mode,
           "covered_chunks": covered, "omitted_files": prep["omitted"], "files": len(prep["files"])}
    if record and mode != "off":
        plane.record_finding(conn, "commit_gate", ref, verdict=verdict, would_block=bool(blocking or semantic_findings),
                             enforced=blocked, deterministic={"belt": [{k: v for k, v in h.items() if k != "line"} for h in hits],
                                                              "debug": debug, "filler": filler}, semantic=semantic, preset=CONSISTENCY,
                             decisions=decisions, mode_="enforce" if blocked else mode)
    return out
