"""Smoke test: retention drops old points; p90 works in a query."""
from tsdb import Database, query

db = Database()
db.set_retention("cpu", 10)
for ts in range(0, 30):
    db.write("cpu", ts, ts)
assert db.retention("cpu") == 10
assert [ts for ts, _ in query(db, "cpu", 0, 100)] == list(range(19, 30)), query(db, "cpu", 0, 100)
assert query(db, "cpu", 0, 100, step=100, agg="p90") == [(0, 28.0)], query(db, "cpu", 0, 100, step=100, agg="p90")
print("smoke ok")
