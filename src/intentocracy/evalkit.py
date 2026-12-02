"""Offline evaluation corpora + live measurement for the gates and routers.

Each suite maps corpus cases through the real subsystem code against a decision client (live Ollaya or a scripted
stand-in) in a throwaway database, and reports what matters for deciding shadow -> enforce: false positives, false
negatives, decision-call count, cache hits and latency. Corpora live in `evals/<suite>/` with their provenance."""
import hashlib
import importlib
import inspect
import json
import time
from pathlib import Path

from . import db, plane

EVALS = Path(__file__).resolve().parents[2] / "evals"


def load(suite: str, name: str = "cases.jsonl") -> list[dict]:
    return [json.loads(l) for l in (EVALS / suite / name).read_text().splitlines() if l.strip()]


def load_dir(suite: str, sub: str = "corpus") -> list[dict]:
    return [json.loads(f.read_text()) for f in sorted((EVALS / suite / sub).glob("*.json"))]


def pctl(vals, q):
    if not vals:
        return None
    vals = sorted(vals)
    return vals[min(len(vals) - 1, int(q * len(vals)))]


def confusion(rows: list[tuple[bool, bool, str]]) -> dict:
    """rows: (expected_positive, predicted_positive, case_id). Positive = the gate should object / flag."""
    tp = [i for e, p, i in rows if e and p]
    fp = [i for e, p, i in rows if not e and p]
    fn = [i for e, p, i in rows if e and not p]
    tn = [i for e, p, i in rows if not e and not p]
    n = len(rows)
    return {"n": n, "tp": len(tp), "fp": len(fp), "fn": len(fn), "tn": len(tn),
            "accuracy": round((len(tp) + len(tn)) / n, 3) if n else None,
            "precision": round(len(tp) / (len(tp) + len(fp)), 3) if tp or fp else None,
            "recall": round(len(tp) / (len(tp) + len(fn)), 3) if tp or fn else None,
            "false_positive_rate": round(len(fp) / (len(fp) + len(tn)), 3) if fp or tn else None,
            "false_negative_rate": round(len(fn) / (len(fn) + len(tp)), 3) if fn or tp else None,
            "false_positives": fp, "false_negatives": fn}


def plane_stats(conn, t0: float) -> dict:
    rows = conn.execute("SELECT cached, latency_ms, input_tokens, state_truncated FROM ollaya_decisions").fetchall()
    live = [r["latency_ms"] for r in rows if not r["cached"] and r["latency_ms"] is not None]
    return {"decision_calls": len(live), "cache_hits": sum(r["cached"] for r in rows),
            "latency_p50_ms": pctl(live, 0.5), "latency_p95_ms": pctl(live, 0.95),
            "input_tokens": sum(r["input_tokens"] or 0 for r in rows), "truncated": sum(1 for r in rows if r["state_truncated"]),
            "wall_s": round(time.monotonic() - t0, 2)}


# --- case identity ----------------------------------------------------------------------------------------------
META = {"id", "note", "source", "family_id", "variant_of"}     # describe a case, are not part of what it IS


def chash(case: dict) -> str:
    """Canonical content hash: two cases with the same hash are the same case, whatever their id or note says."""
    return hashlib.sha256(db.dumps({k: v for k, v in case.items() if k not in META}).encode()).hexdigest()[:16]


def identify(cases: list[dict]) -> list[dict]:
    """Stable identity per case. `id` is explicit or derived from content (stable under reordering); `family_id` /
    `variant_of` are EXPLICIT relationships (no semantic dedup is attempted): a variant belongs to its base's family.
    Returns [{case_id, chash, family, duplicate_of}] aligned with `cases`."""
    out, by_id, first = [], {}, {}
    for c in cases:
        h = chash(c)
        cid = c.get("id") or f"c-{h[:10]}"
        if by_id.setdefault(cid, h) != h:
            raise ValueError(f"case id {cid!r} used for two different cases")
        out.append({"case_id": cid, "chash": h, "duplicate_of": first.get(h)})
        first.setdefault(h, cid)
    up = {}
    for c, o in zip(cases, out):
        if c.get("family_id") and c.get("variant_of"):
            raise ValueError(f"{o['case_id']}: give family_id or variant_of, not both")
        if c.get("variant_of") and c["variant_of"] not in by_id:
            raise ValueError(f"{o['case_id']}: variant_of {c['variant_of']!r} is not a case in this suite")
        up[o["case_id"]] = c.get("family_id") or c.get("variant_of")
    for o in out:
        cid, seen = o["case_id"], set()
        while up.get(cid) and cid not in seen:      # a variant joins its base's family; a family_id is a label
            seen.add(cid)
            cid = up[cid]
        o["family"] = cid
    return out


def case_report(rows: list[dict]) -> dict:
    """rows: [{case_id, chash, family, ok, pred, expect}]. Three honest views of the same results:
    raw (every case counts, duplicates included), independent (exact duplicates collapsed, then ONE vote per task
    family, so paraphrases cannot inflate it) and variant consistency (do variants of a task get the same answer?)."""
    n = len(rows)
    distinct = {}
    for r in rows:
        distinct.setdefault(r["chash"], r)
    fams: dict[str, list[dict]] = {}
    for r in distinct.values():
        fams.setdefault(r["family"], []).append(r)
    fam_acc = [sum(m["ok"] for m in ms) / len(ms) for ms in fams.values()]
    multi = [ms for ms in fams.values() if len(ms) > 1]

    def consistent(ms):
        by: dict = {}
        for m in ms:
            by.setdefault(m["expect"], set()).add(m["pred"])
        return all(len(v) == 1 for v in by.values())
    return {"raw": {"n": n, "accuracy": round(sum(r["ok"] for r in rows) / n, 3) if n else None},
            "independent": {"families": len(fams), "accuracy": round(sum(fam_acc) / len(fam_acc), 3) if fam_acc else None},
            "exact_duplicates": n - len(distinct), "variants": len(distinct) - len(fams),
            "variant_consistency": {"families_with_variants": len(multi),
                                    "consistent": round(sum(consistent(ms) for ms in multi) / len(multi), 3) if multi else None}}


# --- result cache: evaluation results are NOT runtime decision-cache entries ------------------------------------------
BASE_MODULES = ("plane", "window", "ollaya", "evalkit")
SUITE_MODULES = {"completion": ("completion", "classify"), "semantic": ("semantic",), "commit": ("commitgate",),
                 "codesec": ("codesec",), "codectx": ("codectx",), "skillrouter": ("skillrouter", "skills"), "toolout": ("outadmit",), "agentrouter": ("agentrouter",), "drift": ("drift", "commitgate"), "retrieval": ("retrieval",), "interactive": ("interactive",)}
SUITE_VERSION = {s: "1" for s in SUITE_MODULES}     # bump when a corpus or a suite's scoring semantics change


def _mods(suite):
    return [importlib.import_module(f"intentocracy.{m}") for m in (*SUITE_MODULES.get(suite, ()), *BASE_MODULES)]


def impl_digest(suite: str) -> str:
    """The code under test: the suite's modules plus the shared plane. Any edit invalidates that suite's cached results."""
    h = hashlib.sha256()
    for m in _mods(suite):
        h.update(Path(m.__file__).read_bytes())
    return h.hexdigest()[:16]


def preset_fp(suite: str) -> str:
    ps = sorted(f"{v.name}:{v.version}:{v.qhash}" for m in _mods(suite) for v in vars(m).values() if isinstance(v, plane.Preset))
    return hashlib.sha256("\n".join(ps).encode()).hexdigest()[:16]


def model_fp(client) -> str:
    """Effective model + serving runtime (server version, digests of the routed models) when the client can say."""
    rt = getattr(client, "runtime", lambda: None)() if hasattr(client, "runtime") else None
    return hashlib.sha256(db.dumps({"model": getattr(client, "model", None), "runtime": rt}).encode()).hexdigest()[:16]


class EvalCache:
    """Per-case evaluation results in `store` (a DB connection; None = no persistence, nothing reused). `fresh=True` is
    the calibration mode: recompute everything and replace what is stored, so repeated measurement is never hidden."""

    def __init__(self, suite, client, cases, store=None, fresh=False):
        self.suite, self.store, self.fresh = suite, store, fresh
        self.ident = identify(cases)
        self.items = list(zip(cases, self.ident))
        self.parts = (impl_digest(suite), SUITE_VERSION[suite], model_fp(client), preset_fp(suite))
        self.hits = self.misses = 0
        self.rows: list[dict] = []

    def key(self, ident, salt=""):
        """Case id AND content hash: editing a case under the same id must not serve the old answer."""
        return hashlib.sha256("\0".join([self.suite, ident["case_id"], ident["chash"], salt, *self.parts]).encode()).hexdigest()

    def get(self, ident, compute, salt=""):
        """compute() -> dict with at least ok / pred / expect; returned (cached or fresh) with those used for the report.
        `salt` = digest of any input the case reads that is not in the case itself (a fixture tree, a source file)."""
        k = self.key(ident, salt)
        row = self.store.execute("SELECT result FROM eval_results WHERE cache_key=?", (k,)).fetchone() \
            if self.store is not None and not self.fresh else None
        if row is not None:
            self.hits += 1
            self.store.execute("UPDATE eval_results SET hits=hits+1, last_hit_at=? WHERE cache_key=?", (db.now(), k))
            res = db.loads(row[0])
        else:
            self.misses += 1
            res = compute()
            if self.store is not None:
                impl, ver, mfp, pfp = self.parts
                self.store.execute(
                    """INSERT OR REPLACE INTO eval_results(cache_key, suite, suite_version, case_id, impl_digest, model_fp,
                         preset_fp, result, created_at) VALUES (?,?,?,?,?,?,?,?,?)""",
                    (k, self.suite, ver, ident["case_id"], impl, mfp, pfp, db.dumps(res), db.now()))
        if self.store is not None:
            self.store.commit()
        self.rows.append({**{x: ident[x] for x in ("case_id", "chash", "family")}, "ok": bool(res["ok"]),
                          "pred": str(res["pred"]), "expect": str(res["expect"])})
        return res

    def stats(self) -> dict:
        return {"eval_cache": {"hits": self.hits, "computed": self.misses, "fresh": self.fresh,
                               "persisted": self.store is not None}, "cases": case_report(self.rows)}


def _fresh(client):
    conn = db.connect(":memory:")
    return conn, plane.DecisionPlane(conn, client, cache=False)


# --- suites ------------------------------------------------------------------------------------------------------
def tree_digest(path: Path) -> str:
    h = hashlib.sha256()
    for f in sorted(Path(path).rglob("*")) if Path(path).is_dir() else [Path(path)]:
        if f.is_file():
            h.update(str(f.relative_to(path) if Path(path).is_dir() else f.name).encode() + f.read_bytes())
    return h.hexdigest()[:16]


def suite_completion(client, store=None, fresh=False) -> dict:
    from . import completion
    conn, pl = _fresh(client)
    t0, rows = time.monotonic(), []
    plane.set_mode(conn, "completion_gate", "enforce", "eval")
    ec = EvalCache("completion", client, load("completion"), store, fresh)

    for c, ident in ec.items:
        def go(c=c):
            wr = {"STATUS": c["status"], "RESULT": c["final_message"], "EVIDENCE": c.get("evidence", [])}
            checks = {"results": c["checks"], "passed": all(r["exit_code"] == 0 for r in c["checks"])} if c["checks"] else None
            r = completion.evaluate(conn, pl, task=c["task"], worker_return=wr, final_text=c["final_message"],
                                    changed=c["files"], checks=checks, run_id=c["id"])
            return {"pos_expected": c["expect"] in completion.WOULD_BLOCK, "pos": r["would_block"], "ok": r["verdict"] == c["expect"],
                    "label": f"{c['id']}:{c['expect']}->{r['verdict']}", "pred": r["verdict"], "expect": c["expect"]}
        x = ec.get(ident, go)
        rows.append((x["pos_expected"], x["pos"], x["label"]))
    exact = sum(r["ok"] for r in ec.rows)
    return {"suite": "completion", **confusion(rows), "verdict_exact": f"{exact}/{len(ec.rows)}", **ec.stats(), **plane_stats(conn, t0)}


def suite_semantic(client, store=None, fresh=False) -> dict:
    """Case level: an assertion should FAIL exactly when some claim is not what its kind demands. Judged three ways:
    default 0.2/0.8 thresholds, and thresholds calibrated leave-one-case-out (never on the case being judged)."""
    from . import semantic
    conn, pl = _fresh(client)
    t0 = time.monotonic()
    ec = EvalCache("semantic", client, load("semantic"), store, fresh)

    def should_fail(cl):    # holds on a false claim, or lacks on a true claim
        return any((k == "holds") != t for k, p, t in cl)

    def judged_fail(cl, lo, hi):
        return any((p < hi) if k == "holds" else (p > lo) for k, p, t in cl if p is not None)

    scored = []
    for c, ident in ec.items:
        def go(c=c):
            r = semantic.expect(pl, c["text"], holds=[x["claim"] for x in c["claims"] if x["kind"] == "holds"],
                                lacks=[x["claim"] for x in c["claims"] if x["kind"] == "lacks"], context=c["context"] or None)
            by = {(x.expect, x.claim): x.p for x in r.claims}
            cl = [[x["kind"], by.get((x["kind"], x["claim"])), x["true"]] for x in c["claims"]]
            sf, jf = should_fail(cl), judged_fail(cl, *semantic.thresholds())
            return {"claims": cl, "ok": sf == jf, "pred": jf, "expect": sf}
        scored.append((c["id"], ec.get(ident, go)["claims"]))
    default, loo = [], []
    for i, (cid, cl) in enumerate(scored):
        default.append((should_fail(cl), judged_fail(cl, *semantic.thresholds()), cid))
        pts = [(p, t) for j, (_, other) in enumerate(scored) if j != i for k, p, t in other if p is not None]
        th = semantic.calibrate(pts)
        loo.append((should_fail(cl), judged_fail(cl, th["lo"], th["hi"]), cid))
    allpts = [(p, t) for _, cl in scored for k, p, t in cl if p is not None]
    return {"suite": "semantic", "claim_level": semantic.calibrate(allpts), "default_thresholds": confusion(default),
            "calibrated_leave_one_out": confusion(loo), **ec.stats(), **plane_stats(conn, t0)}


def case_patch(c: dict) -> str:
    """A unified patch rebuilt from a corpus case's recorded hunks."""
    out, seen = [], []
    for h in c["hunks"]:
        if h["path"] not in seen:
            seen.append(h["path"])
            out.append(f"diff --git a/{h['path']} b/{h['path']}\n--- a/{h['path']}\n+++ b/{h['path']}")
        out.append(h["text"])
    return "\n".join(out) + "\n"


def suite_commit(client, limit: int | None = None, store=None, fresh=False) -> dict:
    """Three measurements over the jev-commit corpus: the credential belt (secret group), contradiction detection
    (20 swapped-message cases vs 100 real commits assumed to match their own message), and chunk coverage."""
    from . import commitgate
    conn, pl = _fresh(client)
    db.set_config(conn, "plane.budget", {"default": {"calls_per_hour": 10**9}}, "eval")
    t0, secret_rows, secret_rows2, mismatch_rows, calls_per_case, scores = time.monotonic(), [], [], [], [], []
    plane.set_mode(conn, "commit_gate", "enforce", "eval")
    ec = EvalCache("commit", client, load_dir("commit"), store, fresh)
    for c, ident in ec.items:
        g = c["group"]
        if g == "secret":
            def go(c=c):
                r = commitgate.evaluate(conn, None, message=c["message"], patch=case_patch(c), record=False)
                r2 = commitgate.evaluate(conn, pl, message=c["message"], patch=case_patch(c), record=False)
                lab = f"{c['id']}:{c['label']['category']}"
                exp = bool(c["label"]["secret"])
                return {"group": g, "a": [exp, r["blocked"], lab], "b": [exp, r2["blocked"], lab],
                        "ok": r["blocked"] == exp and r2["blocked"] == exp, "pred": r2["blocked"], "expect": exp}
            x = ec.get(ident, go)
            secret_rows.append(tuple(x["a"]))
            secret_rows2.append(tuple(x["b"]))
        elif g in ("mismatch", "real", "over_budget") and (limit is None or len(mismatch_rows) < limit):
            def go(c=c):
                before = conn.execute("SELECT count(*) FROM ollaya_decisions WHERE cached=0").fetchone()[0]
                r = commitgate.evaluate(conn, pl, message=c["message"], patch=case_patch(c), record=False)
                calls = conn.execute("SELECT count(*) FROM ollaya_decisions WHERE cached=0").fetchone()[0] - before
                flagged = any(f["kind"] == "message_contradicts_diff" for f in r["findings"])
                exp = bool(c["label"].get("mismatch"))
                sc = [exp, r["semantic"]["message_matches_diff"], r["semantic"]["scope_creep"]] if r["semantic"] else None
                return {"group": g, "row": [exp, flagged, c["id"]], "calls": calls, "score": sc, "ok": flagged == exp,
                        "pred": flagged, "expect": exp}
            x = ec.get(ident, go)
            mismatch_rows.append(tuple(x["row"]))
            calls_per_case.append(x["calls"])
            if x["score"]:
                scores.append(tuple(x["score"]))

    def auc(pos, neg):
        return round(sum((a > b) + 0.5 * (a == b) for a in pos for b in neg) / (len(pos) * len(neg)), 3) if pos and neg else None

    def sweep(key, low_is_bad):
        rows = []
        for cut in (0.05, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9):
            f = lambda s: (s[key] <= cut) if low_is_bad else (s[key] >= cut)  # noqa: E731
            tp = sum(1 for s in scores if s[0] and f(s)); fp = sum(1 for s in scores if not s[0] and f(s))
            rows.append({"cut": cut, "caught": tp, "of": sum(1 for s in scores if s[0]), "false_alarms": fp,
                         "of_clean": sum(1 for s in scores if not s[0])})
        return rows
    mm = [s for s in scores if s[0]]; ok = [s for s in scores if not s[0]]
    calib = {"match_auc": auc([1 - s[1] for s in mm], [1 - s[1] for s in ok]), "creep_auc": auc([s[2] for s in mm], [s[2] for s in ok]),
             "match_sweep": sweep(1, True), "creep_sweep": sweep(2, False)}
    return {"suite": "commit", "calibration": calib, "secret_belt": confusion(secret_rows), "secret_belt_plus_semantic": confusion(secret_rows2), "contradiction": confusion(mismatch_rows),
            "calls_per_commit_mean": round(sum(calls_per_case) / len(calls_per_case), 2) if calls_per_case else None,
            "calls_per_commit_max": max(calls_per_case, default=None), **ec.stats(), **plane_stats(conn, t0)}


def suite_codesec(client, store=None, fresh=False) -> dict:
    """Verdict per sample project. Positive = the gate must BLOCK. Review-level and rule-level agreement reported too."""
    from . import codesec
    conn, pl = _fresh(client)
    t0, rows, rule_misses = time.monotonic(), [], []
    ec = EvalCache("codesec", client, load("codesec"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            rep = codesec.scan_tree(conn, pl, EVALS / "codesec" / "samples" / c["dir"])
            got = {f["rule"] for f in rep["findings"]}
            return {"row": [c["expect"] == "block", rep["verdict"] == "block", f"{c['dir']}:{c['expect']}->{rep['verdict']}"],
                    "missed": [f"{c['dir']}:{r}" for r in c["rules"] if r not in got], "ok": rep["verdict"] == c["expect"],
                    "pred": rep["verdict"], "expect": c["expect"]}
        x = ec.get(ident, go, salt=tree_digest(EVALS / "codesec" / "samples" / c["dir"]))
        rows.append(tuple(x["row"]))
        rule_misses += x["missed"]
    verdict_ok = sum(r["ok"] for r in ec.rows)
    return {"suite": "codesec", **confusion(rows), "verdict_exact": f"{verdict_ok}/{len(ec.rows)}", "expected_rules_missed": rule_misses,
            **ec.stats(), **plane_stats(conn, t0)}


def suite_codectx(client, root: Path | None = None, store=None, fresh=False) -> dict:
    """Does the exact context contain the symbol the question is about, and how much smaller is it than the naive slice
    (whole files with any hit)? Ground truth is resolved from the live AST, so the corpus survives line shifts."""
    import ast
    from . import codectx
    conn, pl = _fresh(client)
    root = Path(root or EVALS.parent)
    t0, rows, red, calls, ranks = time.monotonic(), [], [], [], []
    ec = EvalCache("codectx", client, load("codectx"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            tree = ast.parse((root / c["file"]).read_text())
            node = next((n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)) and n.name == c["symbol"]), None)
            if node is None:
                return {"skip": True, "ok": False, "pred": "no-symbol", "expect": "found"}
            r = codectx.resolve(conn, pl, root, c["query"])
            hit = [i for i, p in enumerate(r["ranges"]) if p.path == c["file"] and p.start <= node.end_lineno and p.end >= node.lineno]
            return {"skip": False, "label": c["symbol"], "hit": bool(hit), "rank": hit[0] + 1 if hit else None,
                    "reduction": r["stats"]["reduction"], "calls": r["stats"]["decision_calls"], "ok": bool(hit),
                    "pred": "found" if hit else "missed", "expect": "found"}
        # the case reads the repo itself, so the result is only as old as the target file AND the tree it searches
        x = ec.get(ident, go, salt=tree_digest(root / "src") + tree_digest(root / c["file"]))
        if x["skip"]:
            continue
        rows.append((True, x["hit"], x["label"]))
        ranks.append(x["rank"])
        if x["reduction"] is not None:
            red.append(x["reduction"])
        calls.append(x["calls"])
    found = [x for x in ranks if x]
    return {"suite": "codectx", "n": len(rows), "recall": round(len(found) / len(rows), 3) if rows else None,
            "missed": [r[2] for r in rows if not r[1]], "mean_rank_when_found": round(sum(found) / len(found), 2) if found else None,
            "context_reduction_mean": round(sum(red) / len(red), 3) if red else None,
            "queries_using_decisions": sum(1 for c in calls if c), "decision_calls_total": sum(calls), **ec.stats(), **plane_stats(conn, t0)}


def suite_skillrouter(client, store=None, fresh=False) -> dict:
    """Fixture skills (evals/skillrouter/skills) against labelled tasks. Positive = a skill is wanted. Reports the new
    router and the legacy selector side by side, how often each picked exactly the expected skill, and (via case
    identity) the same accuracy over independent task families and the consistency of paraphrased variants."""
    from . import skillrouter, skills
    conn, _ = _fresh(client)
    skills_root = EVALS / "skillrouter" / "skills"
    skills.discover_skills(conn, roots={"fixture": skills_root})
    t0, new_rows, old_rows, new_exact, old_exact = time.monotonic(), [], [], 0, 0
    fp = {"bucket": "code_small_edit", "complexity": 2, "risk": "medium"}
    ec = EvalCache("skillrouter", client, load("skillrouter"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            want = c["expect"]
            picked = skillrouter.select_enforced(conn, c["task"], fp=fp, write=True, ollaya=client)
            legacy = skills.select_skills(conn, c["task"], ollaya=client)
            pn, lo = sorted({s["name"] for s in picked}), sorted({s["name"] for s in legacy})
            exp = [want] if want != "none" else []
            return {"want": want, "new": pn, "old": lo, "ok": pn == exp, "pred": ",".join(pn) or "none", "expect": want}
        x = ec.get(ident, go, salt=tree_digest(skills_root))
        want, pn, lo = x["want"], x["new"], x["old"]
        new_rows.append((want != "none", bool(pn), f"{c['task'][:40]}:{want}->{pn}"))
        old_rows.append((want != "none", bool(lo), f"{c['task'][:40]}:{want}->{lo}"))
        exp = [want] if want != "none" else []
        new_exact += pn == exp
        old_exact += lo == exp
    n = len(ec.rows)
    return {"suite": "skillrouter", "new_router": {**confusion(new_rows), "exact": f"{new_exact}/{n}"},
            "legacy": {**confusion(old_rows), "exact": f"{old_exact}/{n}"}, **ec.stats(), **plane_stats(conn, t0)}


def suite_toolout(client, store=None, fresh=False) -> dict:
    """Failing command outputs vs the legacy tail (`last N chars`), at the SAME character budget. A case is kept when every
    `must_keep` substring (the cause) survives; also reports tokens saved against the raw output and how many ambiguous
    chunks Ollaya had to judge. The judge's drops are measured, not trusted: a droppable chunk that survives costs
    characters, a needed chunk that is lost is a failed case."""
    from . import outadmit
    conn, pl = _fresh(client)
    plane.set_mode(conn, outadmit.SUBSYSTEM, "enforce", "eval")
    t0, rows, saved, legacy_ok, judged = time.monotonic(), [], [], 0, 0
    ec = EvalCache("toolout", client, load("toolout"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            r = outadmit.admit(conn, pl, c["output"], c["task"], budget_chars=outadmit.BUDGET_CHARS)
            need = c["must_keep"] + c.get("needed_ambiguous", [])
            new_ok = all(n in r["admitted"] for n in need)
            old_ok = all(n in outadmit.legacy(c["output"], outadmit.BUDGET_CHARS) for n in need)
            st = r["stats"]
            return {"ok": new_ok, "old_ok": old_ok, "pred": "keeps cause" if new_ok else "loses cause", "expect": "keeps cause",
                    "raw_tokens": st["raw_tokens"], "admitted_tokens": st["admitted_tokens"], "admitted_chars": st["admitted_chars"],
                    "judged": st["judged"], "label": c["id"]}
        x = ec.get(ident, go)
        rows.append((True, x["ok"], x["label"]))
        legacy_ok += x["old_ok"]
        judged += x["judged"]
        saved.append(1 - x["admitted_tokens"] / x["raw_tokens"] if x["raw_tokens"] else 0)
    n = len(rows)
    return {"suite": "toolout", "n_cases": n, "admitted_keeps_cause": f"{sum(r[1] for r in rows)}/{n}",
            "legacy_keeps_cause": f"{legacy_ok}/{n}", "mean_token_saving_vs_raw": round(sum(saved) / n, 3) if n else None,
            "judged_chunks": judged, **confusion(rows), **ec.stats(), **plane_stats(conn, t0)}


def suite_agentrouter(client, store=None, fresh=False) -> dict:
    """Tied candidate sets vs semantic suitability. Baseline = the ranker's arbitrary pick. A case is right when the final
    agent (the pick, or the tie-break's override) is in `expect_any`. Reports the baseline, the tie-break, overrides that fixed
    a wrong pick and overrides that broke a right one."""
    from . import agentrouter
    conn, _ = _fresh(client)
    plane.set_mode(conn, agentrouter.SUBSYSTEM, "enforce", "eval")
    t0, base_ok, new_ok, fixed, broke, overrides = time.monotonic(), 0, 0, 0, 0, 0
    ec = EvalCache("agentrouter", client, load("agentrouter"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            agents = {a["agent_id"]: a for a in c["agents"]}
            cands = [{"agent_id": a, "p_accept": 0.7, "expected_cost": 1.0, "tier": agents[a]["metadata"]["tier"], "isolation": "worktree"}
                     for a in agents]
            pick = next(x for x in cands if x["agent_id"] == c["pick"])
            tb = agentrouter.make_tiebreak(conn, client, c["task"])
            final = tb(cands, pick, agents) or c["pick"]
            return {"ok": final in c["expect_any"], "base_ok": c["pick"] in c["expect_any"], "overrode": final != c["pick"],
                    "pred": final, "expect": "|".join(c["expect_any"])}
        x = ec.get(ident, go)
        base_ok += x["base_ok"]
        new_ok += x["ok"]
        overrides += x["overrode"]
        fixed += x["overrode"] and x["ok"] and not x["base_ok"]
        broke += x["overrode"] and x["base_ok"] and not x["ok"]
    n = len(ec.rows)
    return {"suite": "agentrouter", "n_cases": n, "ranker_only_suitable": f"{base_ok}/{n}", "with_tiebreak_suitable": f"{new_ok}/{n}",
            "overrides": overrides, "fixed_wrong_pick": fixed, "broke_right_pick": broke, **ec.stats(), **plane_stats(conn, t0)}


def suite_drift(client, store=None, fresh=False) -> dict:
    """(task, changed paths) vs the scope-drift gate. Positive = the change list drifts. Rule-explained cases cost no call."""
    from . import drift
    conn, pl = _fresh(client)
    plane.set_mode(conn, drift.SUBSYSTEM, "enforce", "eval")
    t0, rows, asked, ps = time.monotonic(), [], 0, []
    ec = EvalCache("drift", client, load("drift"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            r = drift.evaluate(conn, pl, c["task"], c["changed"])
            return {"pos": r["verdict"] == "drift", "ok": (r["verdict"] == "drift") == c["expect_drift"], "asked": r["p_drift"] is not None,
                    "p": r["p_drift"], "residual": bool(r["residual"]), "pred": r["verdict"],
                    "expect": "drift" if c["expect_drift"] else "pass", "label": c["id"]}
        x = ec.get(ident, go)
        rows.append((c["expect_drift"], x["pos"], x["label"]))
        asked += x["asked"]
        if x["p"] is not None:
            ps.append((c["expect_drift"], x["p"]))
    pos, neg = [p for e, p in ps if e], [p for e, p in ps if not e]
    auc = round(sum((a > b) + 0.5 * (a == b) for a in pos for b in neg) / (len(pos) * len(neg)), 3) if pos and neg else None
    return {"suite": "drift", "n_cases": len(rows), "decision_asked": asked, "rule_resolved": len(rows) - asked, "separation_auc": auc,
            "calibrated": drift.CALIBRATED, **confusion(rows),
            **ec.stats(), **plane_stats(conn, t0)}


def suite_retrieval(client, store=None, fresh=False) -> dict:
    """Tasks labelled needs_memory. Positive = skipping lessons is safe. A harmful skip (memory needed, skipped) is the costly
    error; a missed skip only costs tokens. Reports separation (AUC) of P(needs history) as well as the skip decisions."""
    from . import retrieval
    conn, pl = _fresh(client)
    plane.set_mode(conn, retrieval.SUBSYSTEM, "enforce", "eval")
    t0, rows, ps = time.monotonic(), [], []
    ec = EvalCache("retrieval", client, load("retrieval"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            r = retrieval.decide(conn, pl, c["task"])
            return {"skip": r["skip"], "stage": r["stage"], "p": r["p"], "ok": r["skip"] == (not c["needs_memory"]),
                    "pred": "skip" if r["skip"] else "retrieve", "expect": "retrieve" if c["needs_memory"] else "skip", "label": c["id"]}
        x = ec.get(ident, go)
        rows.append((not c["needs_memory"], x["skip"], x["label"]))
        if x["p"] is not None:
            ps.append((c["needs_memory"], x["p"]))
    pos, neg = [p for e, p in ps if e], [p for e, p in ps if not e]
    auc = round(sum((a > b) + 0.5 * (a == b) for a in pos for b in neg) / (len(pos) * len(neg)), 3) if pos and neg else None
    cm = confusion(rows)
    return {"suite": "retrieval", "n_cases": len(rows), "separation_auc": auc, "harmful_skips": cm["false_positives"],
            "missed_savings": cm["false_negatives"], "rule_resolved": sum(1 for _ in ec.rows) - len(ps), **cm, **ec.stats(), **plane_stats(conn, t0)}


def suite_interactive(client, store=None, fresh=False) -> dict:
    """Snapshots -> the right element or an abstention. Wrong picks are the costly error (an executor would click them);
    an abstention only hands the step back. Reports rule-resolved, Ollaya-resolved, abstained, wrong."""
    from . import interactive
    conn, pl = _fresh(client)
    for sub in interactive.SUBSYSTEM.values():
        plane.set_mode(conn, sub, "enforce", "eval")
    db.set_config(conn, "flag.interactive.browser", True, "eval")
    t0, rows, stages = time.monotonic(), [], {}
    ec = EvalCache("interactive", client, load("interactive"), store, fresh)
    for c, ident in ec.items:
        def go(c=c):
            r = interactive.bind_field(conn, pl, c["goal"], c["elements"]) if c["kind"] == "field" \
                else interactive.pick(conn, pl, "target", c["goal"], c["elements"])
            sh = r["shadow_target"]
            return {"got": r["target"], "stage": r["stage"], "ok": r["target"] == c["expect"], "wrong": r["target"] not in (None, c["expect"]),
                    "shadow": sh, "shadow_ok": sh == c["expect"], "shadow_wrong": sh not in (None, c["expect"]),
                    "pred": str(r["target"]), "expect": str(c["expect"]), "label": c["id"]}
        x = ec.get(ident, go)
        rows.append(x)
        stages[x["stage"]] = stages.get(x["stage"], 0) + 1
    n = len(rows)
    return {"suite": "interactive", "n_cases": n, "calibrated": interactive.CALIBRATED,
            "acted_correct": f"{sum(r['ok'] for r in rows)}/{n}", "acted_wrong": [r["label"] for r in rows if r["wrong"]],
            "shadow_correct": f"{sum(r['shadow_ok'] for r in rows)}/{n}", "shadow_wrong": [r["label"] for r in rows if r["shadow_wrong"]],
            "stages": stages,
            **ec.stats(), **plane_stats(conn, t0)}


def suite_sizing(client, store=None, fresh=False) -> dict:
    """Real commits (task = subject, label = realized diff) vs the classifier. Positive = routed into economic scope
    (low-risk, S, mutating). The harm is a false in-scope: work that was M/L or touched sensitive paths. `client=None`
    measures the deterministic path alone, which is what runs whenever Ollaya is down."""
    from . import classify, economics
    conn, rows, grid, degraded = db.connect(":memory:"), [], {}, 0
    for c in load("sizing"):
        fp = classify.classify(conn, c["task"], client).to_dict()
        pred, scoped = economics.size(fp), economics.in_scope(fp)
        grid.setdefault(c["size"], {}).setdefault(pred, 0)
        grid[c["size"]][pred] += 1
        degraded += fp["degraded"]
        rows.append({"id": c["id"], "scoped": scoped, "safe": c["size"] == "S" and not c["sensitive"],
                     "risk_low": fp["risk"] == "low", "sensitive": c["sensitive"]})
    scoped = [r for r in rows if r["scoped"]]
    return {"suite": "sizing", "n_cases": len(rows), "degraded": degraded, "observed_vs_predicted_size": grid,
            "in_scope": len(scoped), "in_scope_safe": sum(r["safe"] for r in scoped),
            "in_scope_precision": round(sum(r["safe"] for r in scoped) / len(scoped), 3) if scoped else None,
            "false_in_scope": [r["id"] for r in scoped if not r["safe"]],
            "safe_total": sum(r["safe"] for r in rows),
            "sensitive_called_low": [r["id"] for r in rows if r["sensitive"] and r["risk_low"]]}


SUITES = {"completion": suite_completion, "semantic": suite_semantic, "commit": suite_commit, "codesec": suite_codesec,
          "codectx": suite_codectx, "skillrouter": suite_skillrouter, "toolout": suite_toolout, "agentrouter": suite_agentrouter, "drift": suite_drift, "retrieval": suite_retrieval, "interactive": suite_interactive, "sizing": suite_sizing}


def run(suite: str, client, *, store=None, fresh: bool = False) -> dict:
    """Run one suite. `store` = a DB connection holding eval results (None: nothing persisted or reused);
    `fresh=True` = calibration: recompute every case and overwrite its stored result."""
    return SUITES[suite](client, store=store, fresh=fresh)
