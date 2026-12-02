"""CLI output parity: run the same command sequence through the Python CLI and the Rust `intentocracy` binary, each on its own
fresh INTENTOCRACY_HOME seeded identically (offline commands only; no daemon, no agents, no network). Compares exit code and
stdout/stderr after masking ids, timestamps and the home path; stdout that is JSON on both sides is compared as parsed JSON
(Rust maps are key-sorted, Python's keep insertion order).
usage: PYTHONPATH=src python rust/parity/cli_probe.py <path-to-rust-intentocracy-binary>
(or `cd rust && cargo build && cargo test --lib cli_parity_probe -- --ignored`)"""
import json
import os
import re
import subprocess
import sys
import tempfile

RUST = sys.argv[1]
MASK = [(re.compile(r"\b[a-z]+_[0-9a-f]{12}\b"), "<id>"), (re.compile(r"\d{4}-\d\d-\d\dT[\d:.]+Z"), "<ts>")]
SEED = [["graph", "add", "t1", "first task", "--offline", "--value", "8"],
        ["graph", "add", "t2", "second task", "--offline", "--deps", "t1", "--risk", "high"],
        ["graph", "mark", "t1", "DONE", "--offline"],
        ["permit", "agent_x", "network", "--offline", "--ttl-hours", "0"]]
CASES = [["--version"], ["init"], ["status"], ["status", "--limit", "2"], ["leaderboard"], ["leaderboard", "--json"], ["calibration"], ["champions"],
         ["patterns"], ["patterns", "--json"], ["patterns", "--family", "nope"], ["ledger"], ["ledger", "--table"], ["ledger", "--json"], ["ctxecon"],
         ["ctxecon", "--baseline"], ["workflows"], ["skills", "list"], ["memory", "health"], ["memory", "search", "x"], ["graph", "--offline"], ["graph", "show"],
         ["graph", "next", "--offline"], ["graph", "next", "-n", "1", "--offline"], ["audit", "run_000000000000"], ["agent", "a", "--unfiltered", "on", "--offline"],
         ["revoke", "prm_000000000000", "--offline"], ["run", "x"], ["grant", "m_1"], ["pause"], ["graph", "mark", "t1", "DONE"], ["nope"], ["run"], ["memory", "zzz"],
         ["status", "--limit", "x"], ["agent", "a"], ["laya"], ["why", "m_none"]]


def norm(text, home):
    text = text.replace(home, "<home>")
    for rx, to in MASK:
        text = rx.sub(to, text)
    try:
        data = json.loads(text)
        if isinstance(data, list):   # patterns --json: Python registers presets as modules are imported (import-order dependent), Rust registers all up front
            data = [{k: v for k, v in r.items() if k != "cache_identity"} if isinstance(r, dict) else r for r in data]
        return json.dumps(data, sort_keys=True)
    except ValueError:
        return text


def runner(cmd, home, port):
    env = {**os.environ, "INTENTOCRACY_HOME": home, "INTENTOCRACY_PORT": str(port), "INTENTOCRACY_EMBEDDING_BACKEND": "none",
           "OLLAYA_BASE_URL": "http://127.0.0.1:9", "INTENTOCRACY_VAULT": "/nonexistent/vault"}
    def run(argv):
        p = subprocess.run(cmd + argv, env=env, capture_output=True, text=True, timeout=120)
        return p.returncode, norm(p.stdout, home), norm(p.stderr, home)
    return run


port = 1  # nothing listens: the plane is down on both sides
py = runner([sys.executable, "-m", "intentocracy.cli"], tempfile.mkdtemp(prefix="py-home-"), port)
rs = runner([RUST], tempfile.mkdtemp(prefix="rs-home-"), port)
for argv in SEED:
    py(argv), rs(argv)
bad = 0
CODE_ONLY = [["audit", "run_000000000000"]]   # Python: KeyError traceback; Rust: `error: <id>` (both exit 1)
UNORDERED = [["memory", "health"]]            # `_print` of a dict: Python keeps insertion order, Rust maps are key-sorted
for argv in CASES:
    a, b = py(argv), rs(argv)
    if argv in CODE_ONLY and a[0] == b[0]:
        continue
    if argv in UNORDERED and a[0] == b[0] and sorted(a[1].splitlines()) == sorted(b[1].splitlines()):
        continue
    # argparse usage line differs in the option list; compare the `error:` line only
    last = lambda t: t.rstrip().splitlines()[-1].replace("'", "")   # Python >= 3.14 stops quoting argparse choices
    if a[0] == b[0] == 2 and last(a[2]) == last(b[2]):
        continue
    if a != b:
        bad += 1
        print("MISMATCH", argv)
        for name, x, y in zip(("code", "stdout", "stderr"), a, b):
            if x != y:
                print(f"  {name}\n   py  {x[:400]!r}\n   rust{y[:400]!r}")
print(f"{len(CASES) - bad}/{len(CASES)} identical")
sys.exit(1 if bad else 0)
