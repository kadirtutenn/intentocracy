"""Fit routing evidence half-life on a ledger copy: online predictive log-likelihood of each merit vote from earlier
votes of the same agent+bucket, Beta(3,3) prior. Usage: python -I evals/fit_half_life.py <db copy>"""
import math, sqlite3, sys
from datetime import datetime
c = sqlite3.connect(sys.argv[1])
rows = c.execute("""SELECT r.agent_id, t.bucket, e.passed, e.created_at FROM evaluations e JOIN runs r ON r.run_id=e.run_id
                    JOIN tasks t ON t.task_id=r.task_id WHERE e.counts_for_merit=1 ORDER BY e.created_at""").fetchall()
ts = lambda s: datetime.strptime(s, "%Y-%m-%dT%H:%M:%S.%fZ").timestamp() / 86400
for hl in (3, 7, 15, 30, 60, 90, 180, 365, None):
    hist, ll, n = {}, 0.0, 0
    for a, b, p, t in rows:
        t = ts(t); al, be = 3.0, 3.0
        for (q, u) in hist.get((a, b), []):
            w = 0.5 ** ((t - u) / hl) if hl else 1.0
            al, be = al + w * q, be + w * (1 - q)
        pr = al / (al + be)
        ll += math.log(pr if p else 1 - pr); n += 1
        hist.setdefault((a, b), []).append((p, t))
    print(f"half-life {hl}: mean log-lik {ll / n:.4f} over {n}")
