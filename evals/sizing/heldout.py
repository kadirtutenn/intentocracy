"""Out-of-sample check of a text-only size predictor: fit on the committed corpus (one repo), score on other repos.

    python evals/sizing/heldout.py REPO [REPO ...]

Predictor: subject length in characters (shorter = smaller). Reported per held-out repo and pooled: AUC for S vs
M/L, and precision/recall of "predict S when length <= T" with T fixed on the TRAIN corpus alone. Nothing here
changes routing (ADR-013: enforcement is a Human Authority Gate); held-out subjects are never written to disk."""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from build import build  # noqa: E402


def auc(pos, neg):  # P(score_pos < score_neg): shorter text => S, so lower = more S
    wins = sum((p < n) + 0.5 * (p == n) for p in pos for n in neg)
    return wins / (len(pos) * len(neg)) if pos and neg else None


def metrics(rows, t):
    s = [len(r["task"]) for r in rows if r["size"] == "S"]
    o = [len(r["task"]) for r in rows if r["size"] != "S"]
    pred = [r for r in rows if len(r["task"]) <= t]
    tp = sum(r["size"] == "S" for r in pred)
    return {"n": len(rows), "S": len(s), "auc": round(auc(s, o), 3) if auc(s, o) is not None else None,
            "precision_S": round(tp / len(pred), 3) if pred else None, "recall_S": round(tp / len(s), 3) if s else None,
            "base_rate_S": round(len(s) / len(rows), 3)}


def main(repos):
    train = [json.loads(l) for l in (Path(__file__).with_name("cases.jsonl")).read_text().splitlines()]
    s = sorted(len(r["task"]) for r in train if r["size"] == "S")
    t = s[len(s) // 2]  # median S length: fixed from train only
    out = {"threshold_chars": t, "train": metrics(train, t), "heldout": {}}
    pooled = []
    for repo in repos:
        rows = build([Path(repo)])
        pooled += rows
        out["heldout"][Path(repo).name] = metrics(rows, t)
    out["pooled_heldout"] = metrics(pooled, t)
    print(json.dumps(out, indent=1))


if __name__ == "__main__":
    main(sys.argv[1:])
