"""Replay rust/core router_tests::parity_probe cases through the Python router; compare with the Rust decisions.
usage (priors file shared by both sides: <dir>/home/benchmark_priors.json, e.g. a copy of ~/.intentocracy/benchmark_priors.json):
  PARITY_DIR=<dir> cargo test --lib parity_probe -- --ignored
  INTENTOCRACY_HOME=<dir>/home PYTHONPATH=src python rust/parity/router_probe.py <dir>"""
import json
import sys
from pathlib import Path

from intentocracy import db, lanes, router

d = Path(sys.argv[1])
conn = db.connect(str(d / "py.db"))
cases = json.loads((d / "cases.json").read_text())
rust = json.loads((d / "rust.json").read_text())
bad = 0
for case, want in zip(cases, rust):
    try:
        got = router.route(conn, case["task_id"], case["fp"], case["cands"], busy=set(case["busy"]) or None)
        got.pop("routing_id")
        got = json.loads(db.dumps(got))
    except lanes.SlotWait as e:
        got = {"error": str(e)}
    if got != want:
        bad += 1
        print("MISMATCH", case["task_id"], case["fp"]["bucket"], case["fp"]["risk"])
        if "error" in got or "error" in want:
            print("  py:", got.get("error"), "rust:", want.get("error"))
        else:
            for k in got:
                if got[k] != want.get(k):
                    print("  field", k)
                    print("   py  ", json.dumps(got[k], sort_keys=True)[:600])
                    print("   rust", json.dumps(want.get(k), sort_keys=True)[:600])
print(f"{len(cases) - bad}/{len(cases)} identical")
