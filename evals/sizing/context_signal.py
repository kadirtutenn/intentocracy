"""Can the orchestrator size a task BEFORE routing from the task text plus the repository as it was?

    python evals/sizing/context_signal.py REPO [REPO ...]

For every commit: task = subject, label = realized diff (build.size_label), features computed on the PARENT tree
(what an orchestrator would see; the commit's own files cannot leak). No model call, no index:
    spread   files containing any distinctive term of the task (git grep on the parent tree)
    focus    files containing at least two of them
    named    paths or file names written in the task that exist in the parent tree
    length   characters in the task (the predictor already rejected in heldout.py; kept as the baseline)
Reported per repo and pooled: AUC for S vs M/L (lower feature = more S) and Spearman rho against realized files.
The bar is the one docs/EVALUATION.md set: held-out AUC >= 0.65 on >= 300 tasks. Subjects are never written to disk."""
import json
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from build import commits, size_label  # noqa: E402
from heldout import auc  # noqa: E402

STOP = set("""about above add added adds after again all also and any are because been before being between both but can change
changed changes clean cleanup code could does done each feat feature fix fixed fixes for from have improve into its make
more most must new not now only other out over refactor remove removed rename same should some such support test tests than
that the their them then there these they this those through update updated use used uses using was were what when where
which while will with without work""".split())
MAX_TERMS = 8


def terms(task: str) -> list[str]:
    words = re.findall(r"[A-Za-z_][A-Za-z0-9_]{3,}", task)
    seen, out = set(), []
    for w in sorted(words, key=len, reverse=True):   # longest first: identifiers carry more signal than short words
        if w.lower() not in STOP and w.lower() not in seen:
            seen.add(w.lower())
            out.append(w)
    return out[:MAX_TERMS]


def git(repo: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True).stdout


def features(repo: Path, sha: str, task: str) -> dict | None:
    parent = git(repo, "rev-parse", "--verify", "-q", f"{sha}^").strip()
    if not parent:
        return None   # root commit: no tree to look at
    hits: dict[str, int] = {}
    for t in terms(task):
        for line in git(repo, "grep", "-l", "-i", "-F", "-e", t, parent, "--").splitlines():
            path = line.split(":", 1)[-1]
            hits[path] = hits.get(path, 0) + 1
    tree = set(git(repo, "ls-tree", "-r", "--name-only", parent).splitlines())
    names = {Path(p).name for p in tree}
    named = sum(1 for w in re.findall(r"[\w./-]+\.\w{1,5}\b|[\w-]+/[\w./-]+", task) if w in tree or Path(w).name in names)
    return {"spread": len(hits), "focus": sum(1 for n in hits.values() if n >= 2), "named": named, "length": len(task)}


def spearman(xs: list[float], ys: list[float]) -> float | None:
    def rank(v):
        order = sorted(range(len(v)), key=v.__getitem__)
        r = [0.0] * len(v)
        i = 0
        while i < len(order):
            j = i
            while j + 1 < len(order) and v[order[j + 1]] == v[order[i]]:
                j += 1
            for k in range(i, j + 1):
                r[order[k]] = (i + j) / 2
            i = j + 1
        return r
    if len(xs) < 3:
        return None
    rx, ry = rank(xs), rank(ys)
    mx, my = sum(rx) / len(rx), sum(ry) / len(ry)
    den = (sum((a - mx) ** 2 for a in rx) * sum((b - my) ** 2 for b in ry)) ** 0.5
    return round(sum((a - mx) * (b - my) for a, b in zip(rx, ry)) / den, 3) if den else None


def score(rows: list[dict]) -> dict:
    out = {"n": len(rows), "S": sum(r["size"] == "S" for r in rows)}
    for f in ("spread", "focus", "named", "length"):
        s = [r[f] for r in rows if r["size"] == "S"]
        o = [r[f] for r in rows if r["size"] != "S"]
        a = auc(s, o)
        out[f] = {"auc": None if a is None else round(a, 3), "rho_files": spearman([r[f] for r in rows], [r["files"] for r in rows])}
    return out


def main(repos: list[str]) -> None:
    out, pooled = {}, []
    for repo in map(Path, repos):
        rows = []
        for sha, subject, files in commits(repo):
            if (f := features(repo, sha, subject)) is not None:
                n = len(files)
                rows.append({**f, "files": n, "size": size_label(n, sum(l for _, l in files))})
        out[repo.name] = score(rows)
        pooled += rows
    out["pooled"] = score(pooled)
    print(json.dumps(out, indent=1))


if __name__ == "__main__":
    main(sys.argv[1:])
