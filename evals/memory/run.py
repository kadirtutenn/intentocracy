"""Memory (RAG) benchmark: retrieval quality, latency, scaling and token economy of `intentocracy.memory.search`.

Offline. Reads a COPY of a ledger (default: the historical backup; `INTENTOCRACY_REPLAY_DB` overrides), never the source.
The only model calls are local Ollama ones (embedding of queries; `gen` asks a small local model for one question per
note). Query text is derived from private notes, so it stays in $MEMBENCH_WORK (outside the repo); `results.json` holds
ids-free aggregates only.

    uv run python evals/memory/run.py selfcheck
    uv run python evals/memory/run.py gen       # once; resumable; local model only
    uv run python evals/memory/run.py run       # -> evals/memory/results.json
"""
import hashlib
import json
import math
import os
import random
import re
import sqlite3
import statistics
import sys
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "src"))
from intentocracy import ctxecon, db, evalkit, memory, plane  # noqa: E402
from intentocracy.config import load_settings  # noqa: E402

SRC = Path(os.environ.get("INTENTOCRACY_REPLAY_DB", "~/hilren-livetest-backup/dot-intentocracy/intentocracy.db")).expanduser()
WORK = Path(os.environ.get("MEMBENCH_WORK", "~/.cache/intentocracy-membench")).expanduser()
GEN_MODEL = os.environ.get("MEMBENCH_GEN_MODEL", "qwen3.5:2b")
N_GEN, SEED, BOOT = 150, 7, 2000
SCALE = (1000, 5000, 20000)
PROD = {"k": 3, "max_chars": 1200}    # memory.lessons_for defaults: what one mandate may spend on recalled memory


# --- statistics (selfcheck pins these) -------------------------------------------------------------------------------
def metrics(ranks: list) -> dict:
    """ranks: 1-based rank of the relevant item per query, None = not retrieved in the top 10."""
    n = len(ranks)
    return {"n": n, **{f"recall@{k}": round(sum(1 for r in ranks if r and r <= k) / n, 3) for k in (1, 3, 5, 10)},
            "mrr@10": round(sum(1 / r for r in ranks if r) / n, 3)}


def boot_diff(a: list, b: list) -> dict:
    """Paired bootstrap over queries of mean(a) - mean(b); 95% percentile interval."""
    rng, n = random.Random(0), len(a)
    d = [x - y for x, y in zip(a, b)]
    means = sorted(sum(d[rng.randrange(n)] for _ in range(n)) / n for _ in range(BOOT))
    return {"diff": round(sum(d) / n, 3), "ci95": [round(means[int(BOOT * .025)], 3), round(means[int(BOOT * .975) - 1], 3)]}


def sign_p(wins: int, losses: int) -> float:
    """Exact two-sided sign test on discordant pairs."""
    n, k = wins + losses, min(wins, losses)
    return 1.0 if n == 0 else round(min(1.0, 2 * sum(math.comb(n, i) for i in range(k + 1)) / 2 ** n), 4)


def pct(xs: list, q: float) -> float:
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))]


def lat(xs: list) -> dict:
    return {"n": len(xs), "p50_ms": round(pct(xs, .5) * 1e3, 2), "p95_ms": round(pct(xs, .95) * 1e3, 2),
            "mean_ms": round(statistics.fmean(xs) * 1e3, 2)}


def cosine_legacy(a, b) -> float:
    """The pure-Python cosine memory.py shipped with until this benchmark; kept as the "before" arm."""
    dot = sum(x * y for x, y in zip(a, b))
    na, nb = math.sqrt(sum(x * x for x in a)), math.sqrt(sum(y * y for y in b))
    return dot / (na * nb) if na and nb else 0.0


# --- corpus -----------------------------------------------------------------------------------------------------------
def copy_db(src: Path, name: str):
    WORK.mkdir(parents=True, exist_ok=True)
    dest = WORK / name
    for f in WORK.glob(name + "*"):
        f.unlink()
    s, d = sqlite3.connect(f"file:{src}?mode=ro", uri=True), sqlite3.connect(dest)
    s.backup(d)
    s.close()
    d.close()
    return db.connect(dest)


class CachedEmbedder:
    """Real local embedder; each distinct text is embedded once and its latency recorded."""

    def __init__(self, inner):
        self.inner, self.model, self.cache, self.lat = inner, inner.model, {}, []

    def embed(self, texts):
        for t in texts:
            if t not in self.cache:
                t0 = time.perf_counter()
                self.cache[t] = self.inner.embed([t])[0]
                self.lat.append(time.perf_counter() - t0)
        return [self.cache[t] for t in texts]


def live_notes(conn, model):
    return conn.execute("""SELECT m.memory_id, m.text FROM memory_documents m JOIN memory_embeddings e
                           ON e.memory_id=m.memory_id AND e.model=? AND e.content_hash=m.content_hash
                           WHERE m.entity_type='vault_note' AND m.superseded_by IS NULL ORDER BY m.memory_id""", (model,)).fetchall()


def title_of(text: str) -> str:
    m = re.match(r"vault .*? note (.+?): ", text)
    return m.group(1) if m else ""


def gen() -> None:
    """One question per sampled note from a LOCAL model, told not to reuse the title. Cached, resumable."""
    conn = copy_db(SRC, "mem.db")
    notes = live_notes(conn, load_settings().embed_model)
    sample = random.Random(SEED).sample(notes, min(N_GEN, len(notes)))
    out = WORK / "queries.jsonl"
    done = {json.loads(l)["memory_id"] for l in out.read_text().splitlines()} if out.exists() else set()
    with out.open("a") as f:
        for r in sample:
            if r["memory_id"] in done:
                continue
            prompt = ("Below is a note. Write ONE short question (at most 14 words) that a person who has never seen this "
                      "note might type to find it. Use your own words; do not reuse the note's title. Reply with the "
                      "question only.\n\nNOTE:\n" + r["text"][:900])
            req = urllib.request.Request(load_settings().embed_url + "/api/generate", headers={"Content-Type": "application/json"},
                                         data=json.dumps({"model": GEN_MODEL, "prompt": prompt, "stream": False, "think": False,
                                                          "options": {"temperature": 0, "seed": SEED, "num_predict": 60}}).encode())
            with urllib.request.urlopen(req, timeout=120) as resp:
                q = json.loads(resp.read())["response"].strip().splitlines()[0].strip(' "\'')
            if len(q.split()) >= 3:
                f.write(json.dumps({"memory_id": r["memory_id"], "query": q}) + "\n")
                f.flush()
    print(f"{len(out.read_text().splitlines())} queries in {out}")


# --- measurements -----------------------------------------------------------------------------------------------------
def search(conn, q, arm, emb, **kw):
    """One arm through the production function. fts: no embedder; vector: lexical side switched off; hybrid: as shipped."""
    if arm == "fts":
        return memory.search(conn, q, embedder=None, **kw)
    if arm == "hybrid":
        return memory.search(conn, q, embedder=emb, **kw)
    keep, memory.fts_query = memory.fts_query, lambda _t: None
    try:
        return memory.search(conn, q, embedder=emb, **kw)
    finally:
        memory.fts_query = keep


def quality(conn, emb, pairs, types) -> dict:
    """pairs: [(query, {relevant memory ids})]. Rank of the first relevant hit in the top 10, per arm, paired."""
    ranks = {a: [] for a in ("fts", "vector", "hybrid")}
    for q, rel in pairs:
        for a in ranks:
            hits = search(conn, q, a, emb, k=10, max_chars=10 ** 9, entity_types=types)
            ranks[a].append(next((i + 1 for i, h in enumerate(hits) if h["memory_id"] in rel), None))
    rr = {a: [1 / r if r else 0.0 for r in v] for a, v in ranks.items()}
    top = {a: [r == 1 for r in v] for a, v in ranks.items()}
    out = {a: metrics(v) for a, v in ranks.items()}
    for b in ("fts", "vector"):
        w = sum(1 for x, y in zip(top["hybrid"], top[b]) if x and not y)
        l = sum(1 for x, y in zip(top["hybrid"], top[b]) if y and not x)
        out[f"hybrid_minus_{b}"] = {"mrr@10": boot_diff(rr["hybrid"], rr[b]),
                                    "recall@1_discordant": {"hybrid_only": w, f"{b}_only": l, "sign_test_p": sign_p(w, l)}}
    return out


def overlap(pairs_text) -> float:
    """Mean share of a query's content words (>=4 chars) that also occur in its note's title: how lexical the set is."""
    def w(t):
        return set(re.findall(r"\w{4,}", t.lower())) - memory.STOPWORDS
    xs = [len(w(q) & w(t)) / len(w(q)) for q, t in pairs_text if w(q)]
    return round(statistics.fmean(xs), 3) if xs else 0.0


def repeated_tasks(conn) -> list:
    """Real repeats, no look-ahead: the query is a later run's request, relevant = EARLIER remembered outcomes (accepted or
    failed) of the SAME request text. The later run's own memory is retired in the copy first. (tasks.fingerprint is a
    classification, not an identity, so it is not used as the label.)"""
    rows = conn.execute("""SELECT m.memory_id, i.raw_request FROM memory_documents m
        JOIN runs r ON r.run_id=m.entity_id JOIN missions ms ON ms.mission_id=r.mission_id
        JOIN intents i ON i.intent_id=ms.intent_id WHERE m.entity_type IN ('task_signature','failure_summary')
        AND m.superseded_by IS NULL ORDER BY m.created_at""").fetchall()
    seen, pairs = {}, []
    for r in rows:
        key = " ".join(r["raw_request"].lower().split())[:200]
        if key in seen:
            pairs.append((r["raw_request"], set(seen[key]), r["memory_id"]))
        seen.setdefault(key, []).append(r["memory_id"])
    return pairs


def latency(conn, emb, queries) -> dict:
    """Wall time of one production search over the whole live corpus. Query vectors are pre-embedded, so `hybrid` is the
    store's own cost; the embedding call is reported separately."""
    out = {}
    for name, arm, cos in (("fts", "fts", None), ("hybrid", "hybrid", None), ("hybrid_legacy_cosine", "hybrid", cosine_legacy)):
        keep = memory._cosine
        if cos:
            memory._cosine = cos
        try:
            xs = []
            for q in queries:
                t0 = time.perf_counter()
                search(conn, q, arm, emb, k=5, max_chars=1500)
                xs.append(time.perf_counter() - t0)
        finally:
            memory._cosine = keep
        out[name] = lat(xs)
    return out


def same_ranking(conn, emb, queries) -> str:
    """The shipped cosine must rank exactly as the legacy one."""
    same = 0
    for q in queries:
        a = [h["memory_id"] for h in search(conn, q, "vector", emb, k=10, max_chars=10 ** 9)]
        keep, memory._cosine = memory._cosine, cosine_legacy
        try:
            b = [h["memory_id"] for h in search(conn, q, "vector", emb, k=10, max_chars=10 ** 9)]
        finally:
            memory._cosine = keep
        same += a == b
    return f"{same}/{len(queries)}"


def scaling(conn, emb, queries) -> list:
    """Synthetic growth: the real documents and vectors repeated to N (unique text suffix, same vector bytes). Measures cost
    only; retrieval quality at these sizes is NOT measured."""
    base = conn.execute("""SELECT m.entity_type, m.text, e.vector, e.dim FROM memory_documents m JOIN memory_embeddings e
                           ON e.memory_id=m.memory_id AND e.model=? WHERE m.superseded_by IS NULL""", (emb.model,)).fetchall()
    out = []
    for n in SCALE:
        path = WORK / "scale.db"
        for f in WORK.glob("scale.db*"):
            f.unlink()
        c = db.connect(path)
        docs, vecs = [], []
        for i in range(n):
            b = base[i % len(base)]
            text = f"{b['text']} variant{i}"
            mid = f"mem_{i:07d}"
            h = hashlib.sha256(text.encode()).hexdigest()
            docs.append((mid, b["entity_type"], mid, text, h, db.now()))
            vecs.append((mid, emb.model, b["dim"], h, b["vector"], db.now()))
        c.executemany("INSERT INTO memory_documents(memory_id, entity_type, entity_id, text, content_hash, created_at) VALUES (?,?,?,?,?,?)", docs)
        c.executemany("INSERT INTO memory_embeddings(memory_id, model, dim, content_hash, vector, created_at) VALUES (?,?,?,?,?,?)", vecs)
        c.commit()
        tokens = sum(plane.est_tokens(d[3]) for d in docs)
        l = latency(c, emb, queries[:15])
        got = [plane.est_tokens("\n".join(h["text"] for h in search(c, q, "hybrid", emb, **PROD))) for q in queries[:15]]
        out.append({"documents": n, "corpus_tokens": tokens, "db_bytes": path.stat().st_size,
                    "returned_tokens_mean": round(statistics.fmean(got)), **{k: v["p50_ms"] for k, v in l.items()}})
        c.close()
    for f in WORK.glob("scale.db*"):
        f.unlink()
    return out


def token_economy(conn, emb, queries) -> dict:
    """What one mandate spends on recalled memory at the production budget vs carrying the whole memory in the prompt."""
    live = conn.execute("SELECT entity_type, text FROM memory_documents WHERE superseded_by IS NULL").fetchall()
    by = {}
    for r in live:
        by[r["entity_type"]] = by.get(r["entity_type"], 0) + plane.est_tokens(r["text"])
    total = sum(by.values())
    got = [plane.est_tokens("\n".join(h["text"] for h in search(conn, q, "hybrid", emb, **PROD))) for q in queries]
    mean = statistics.fmean(got)
    bodies = [plane.est_tokens(r[0]) for r in conn.execute("SELECT body FROM mandates")]
    return {"live_documents": len(live), "whole_memory_tokens": total, "whole_memory_tokens_by_type": by,
            "budget": PROD, "returned_tokens": {"mean": round(mean), "p95": pct(got, .95), "max": max(got)},
            "share_of_whole_memory": round(mean / total, 5), "reduction_factor": round(total / mean, 1) if mean else None,
            "superseded_kept_out": conn.execute("SELECT count(*) FROM memory_documents WHERE superseded_by IS NOT NULL").fetchone()[0],
            "compiled_mandate_tokens": {"n": len(bodies), "p50": pct(bodies, .5), "p90": pct(bodies, .9), "max": max(bodies)} if bodies else None}


def ledger(conn) -> dict:
    """Where the ledger's tokens went (ctxecon definitions; nothing imputed)."""
    ag = ctxecon.report(conn)["by_agent"]
    s = {k: sum(a["tokens"].get(k) or 0 for a in ag) for k in ("known_total", "fresh", "cache_read", "cache_write", "output")}
    inp = s["fresh"] + s["cache_read"] + s["cache_write"]
    return {"agents": len(ag), **{k: sum(a[k] for a in ag) for k in ("attempts", "accepted", "verified_accepted")}, "tokens": s,
            "cache_read_share_of_input": round(s["cache_read"] / inp, 3) if inp else None,
            "output_share_of_tokens": round(s["output"] / s["known_total"], 3) if s["known_total"] else None}


def suites() -> dict:
    """The deterministic path (no model) of the context-layer suites that already exist in evalkit."""
    keep = {"toolout": ("n_cases", "admitted_keeps_cause", "legacy_keeps_cause", "mean_token_saving_vs_raw"),
            "codectx": ("n", "recall", "mean_rank_when_found", "context_reduction_mean", "decision_calls_total"),
            "retrieval": ("n_cases", "harmful_skips", "missed_savings", "rule_resolved")}
    out = {}
    for s, ks in keep.items():
        try:
            r = evalkit.run(s, None)
            out[s] = {k: r.get(k) for k in ks}
        except Exception as e:  # noqa: BLE001 - one broken suite must not hide the others
            out[s] = {"error": f"{type(e).__name__}: {e}"[:200]}
    return out


def published() -> dict:
    """Paired worker-run experiments already in the repo, quoted with their own significance statements."""
    t = json.loads((ROOT / "evals/toolset/results.json").read_text())
    a = json.loads((ROOT / "evals/discrim/arms_results.json").read_text())
    return {"toolset": {arm: {"accepted": f"{v['accepted']}/{v['runs']}", **v["per_accepted"]} for arm, v in t["arms"].items()},
            "pipeline_vs_bare": {"per_accepted": a["per_accepted"], "paired_tokens": a["paired"]["bare_vs_pipeline"]["tok"]}}


def run() -> None:
    qfile = WORK / "queries.jsonl"
    if not qfile.exists():
        sys.exit("no queries: run `gen` first")
    conn = copy_db(SRC, "mem.db")
    emb = CachedEmbedder(memory.embedder_from(load_settings()))
    notes = {r["memory_id"]: r["text"] for r in live_notes(conn, emb.model)}
    gen_q = [json.loads(l) for l in qfile.read_text().splitlines()]
    gen_q = [g for g in gen_q if g["memory_id"] in notes]
    gen_pairs = [(g["query"], {g["memory_id"]}) for g in gen_q]
    title_pairs = [(title_of(t), {m}) for m, t in notes.items() if len(title_of(t).split()) >= 2]
    queries = [q for q, _ in gen_pairs]
    res = {"source": {"db": SRC.name, "runs": conn.execute("SELECT count(*) FROM runs").fetchone()[0],
                      "memory_documents": conn.execute("SELECT count(*) FROM memory_documents").fetchone()[0],
                      "embedding_model": emb.model, "query_model": GEN_MODEL, "python": sys.version.split()[0]}}
    res["quality"] = {
        "generated_questions": {"lexical_overlap_with_title": overlap([(g["query"], title_of(notes[g["memory_id"]])) for g in gen_q]),
                                **quality(conn, emb, gen_pairs, ["vault_note"])},
        "titles_known_item": quality(conn, emb, title_pairs, ["vault_note"])}
    # repeated tasks: retire each query's own memory in a fresh copy, so only earlier outcomes can answer
    rep = repeated_tasks(conn)
    c2 = copy_db(SRC, "mem2.db")
    c2.execute(f"UPDATE memory_documents SET superseded_by='bench' WHERE memory_id IN ({','.join('?' * len(rep))})", [p[2] for p in rep])
    c2.commit()
    earlier = [(q, rel - {p[2] for p in rep}) for q, rel, _ in rep]
    earlier = [p for p in earlier if p[1]]
    res["quality"]["repeated_tasks"] = {"descriptive_only": len(earlier) < 20,
                                        **quality(c2, emb, earlier, ["task_signature", "failure_summary"])}
    c2.close()
    res["latency_real_corpus"] = {**latency(conn, emb, queries), "embed_query_call": lat(emb.lat),
                                  "ranking_identical_to_legacy_cosine": same_ranking(conn, emb, queries[:40])}
    res["tokens"] = token_economy(conn, emb, queries)
    res["scaling_synthetic"] = scaling(conn, emb, queries)
    res["ledger"] = {"historical": ledger(conn)}
    live = Path("~/.intentocracy/intentocracy.db").expanduser()
    if live.exists():
        res["ledger"]["live"] = ledger(copy_db(live, "live.db"))
    res["context_layers_deterministic"] = suites()
    res["published_experiments"] = published()
    (Path(__file__).parent / "results.json").write_text(json.dumps(res, indent=1) + "\n")
    print(json.dumps(res, indent=1))


def selfcheck() -> None:
    assert metrics([1, 2, None, 5]) == {"n": 4, "recall@1": .25, "recall@3": .5, "recall@5": .75, "recall@10": .75, "mrr@10": .425}
    assert sign_p(8, 0) == 0.0078 and sign_p(3, 3) == 1.0 and sign_p(0, 0) == 1.0
    b = boot_diff([1.0] * 50, [0.0] * 50)
    assert b["diff"] == 1.0 and b["ci95"] == [1.0, 1.0]
    z = boot_diff([1.0, 0.0] * 25, [0.0, 1.0] * 25)
    assert z["ci95"][0] < 0 < z["ci95"][1]
    a, c = [0.1 * i for i in range(1, 9)], [0.3 * (9 - i) for i in range(1, 9)]
    assert abs(memory._cosine(a, c) - cosine_legacy(a, c)) < 1e-9 and memory._cosine([0.0], [1.0]) == 0.0
    assert title_of("vault Agents note Harness Overhead: body text") == "Harness Overhead"
    assert pct([3, 1, 2], .5) == 2
    print("selfcheck ok")


if __name__ == "__main__":
    {"gen": gen, "run": run, "selfcheck": selfcheck}[sys.argv[1] if len(sys.argv) > 1 else "selfcheck"]()
