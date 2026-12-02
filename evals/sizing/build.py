"""Build the sizing corpus from real git history: commit subject = the task, the realized diff = the label.

    python evals/sizing/build.py [--out FILE] REPO [REPO ...]

Labels come from the diff, never from the classifier: size by files/lines touched (lockfiles and generated files
excluded), `sensitive` by paths a low-risk S mandate must not touch. A commit is one human-accepted unit of work, so
this measures how often a task that LOOKS small is routed as S when the work it actually became was not."""
import argparse
import json
import re
import subprocess
from pathlib import Path

GENERATED = re.compile(r"(\.lock$|package-lock\.json$|Package\.resolved$|\.pbxproj$|\.min\.|(^|/)(dist|build|\.build)/|\.jsonl$)")
SENSITIVE = re.compile(r"(^|/)(\.env|secrets?|auth|payments?|billing|migrations?|\.github/workflows|deploy|infra|terraform)\b|"
                       r"\.(pem|key|plist)$|credential", re.I)
NOISE = re.compile(r"^(merge|wip|revert|initial commit|first commit)\b", re.I)


def size_label(files: int, lines: int) -> str:
    return "S" if files <= 2 and lines <= 60 else "M" if files <= 6 and lines <= 300 else "L"


def commits(repo: Path):
    log = subprocess.run(["git", "-C", str(repo), "log", "--no-merges", "--format=%x00%H%x01%s", "--numstat"],
                         capture_output=True, text=True, check=True).stdout
    for block in log.split("\0")[1:]:
        head, _, stat = block.partition("\n")
        sha, _, subject = head.partition("\x01")
        rows = [l.split("\t") for l in stat.splitlines() if l.count("\t") == 2]
        files = [(p, int(a) + int(d)) for a, d, p in rows if a.isdigit() and d.isdigit() and not GENERATED.search(p)]
        if files and subject.strip() and not NOISE.match(subject):
            yield sha, subject.strip(), files


def build(repos: list[Path]) -> list[dict]:
    out = []
    for repo in repos:
        for sha, subject, files in commits(repo):
            n, lines = len(files), sum(l for _, l in files)
            out.append({"id": f"{repo.name}-{sha[:8]}", "task": subject, "files": n, "lines": lines,
                        "size": size_label(n, lines), "sensitive": any(SENSITIVE.search(p) for p, _ in files),
                        "source": repo.name})
    return out


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("repos", nargs="+", type=Path)
    ap.add_argument("--out", type=Path, default=Path(__file__).with_name("cases.jsonl"))
    a = ap.parse_args()
    cases = build(a.repos)
    a.out.write_text("".join(json.dumps(c, ensure_ascii=False) + "\n" for c in cases))
    print(f"{len(cases)} cases -> {a.out}")
