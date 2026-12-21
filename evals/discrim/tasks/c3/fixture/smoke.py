"""Smoke test: IN list and a grouped count on SQLite."""
import sqlite3

from sqlb import Col, Select, count

db = sqlite3.connect(":memory:")
db.execute("CREATE TABLE t (name TEXT, dept TEXT)")
db.executemany("INSERT INTO t VALUES (?, ?)", [("a", "x"), ("b", "x"), ("c", "y")])

sql, params = Select("t").columns("name").where(Col("name").in_(["a", "c"])).order_by("name").compile()
assert [r[0] for r in db.execute(sql, params)] == ["a", "c"], sql

sql, params = (Select("t").columns("dept", count()).group_by("dept")
               .having(count() > 1).compile())
assert list(db.execute(sql, params)) == [("x", 2)], sql
print("smoke ok")
