"""Diff Python vs Rust daemon GET responses. Usage: compare.py PY_URL RUST_URL TOKEN [path ...]
Masks ids/timestamps; exits 1 on any difference."""
import json, re, sys, urllib.request

MASK = [(re.compile(r"\b[a-z]+_[0-9a-f]{12}\b"), "<id>"),
        (re.compile(r"\d{4}-\d\d-\d\dT[\d:.]+Z"), "<ts>")]
DEFAULT = ["/health", "/status", "/approvals", "/missions", "/projects", "/agents", "/runs",
           "/permissions", "/policy", "/models", "/graph/summary", "/events/latest"]

def get(base, path, token):
    req = urllib.request.Request(base + path, headers={"X-Intentocracy-Token": token})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()

def norm(s):
    for rx, to in MASK:
        s = rx.sub(to, s)
    try:
        return json.dumps(json.loads(s), sort_keys=True, indent=1)
    except ValueError:
        return s

def main(py, rs, token, *paths):
    bad = 0
    for p in paths or DEFAULT:
        a, b = get(py, p, token), get(rs, p, token)
        same = a[0] == b[0] and norm(a[1]) == norm(b[1])
        print(("OK  " if same else "DIFF"), p, a[0], b[0])
        bad += not same
    sys.exit(1 if bad else 0)

if __name__ == "__main__":
    main(*sys.argv[1:])
