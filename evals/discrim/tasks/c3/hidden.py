"""Hidden verdict for c3 (sqlb IN / NULL / COUNT / GROUP BY / HAVING)."""
import signal
import sqlite3
import sys
import traceback

signal.alarm(30)
N = 0


def check(cond, msg):
    global N
    N += 1
    if not cond:
        print(f"FAIL [{N}]: {msg}")
        sys.exit(1)


def raises(exc, fn, *a, **kw):
    try:
        fn(*a, **kw)
    except exc:
        return True
    except Exception:
        return False
    return False


ROWS = [("ann", "eng", 31, None), ("bob", "eng", 45, "ann"), ("cid", "ops", 28, "ann"),
        ("dee", "ops", 52, None), ("eve", "eng", 23, "bob"), ("fay", "hr", 39, "dee"),
        ('q"t', "hr", 30, "fay")]


def main():
    from sqlb import Col, Select, SQLITE, POSTGRES, count

    db = sqlite3.connect(":memory:")
    db.execute("CREATE TABLE people (name TEXT, dept TEXT, age INT, boss TEXT)")
    db.executemany("INSERT INTO people VALUES (?, ?, ?, ?)", ROWS)

    def run(q):
        sql, params = q.compile(SQLITE)
        return [tuple(r) for r in db.execute(sql, params)]

    P = Select("people")
    name, age, dept, boss = Col("name"), Col("age"), Col("dept"), Col("boss")

    # --- regression: existing rendering ------------------------------------
    q = P.columns("name").where((age > 30) | ~(dept == "eng")).order_by("age", desc=True).limit(2, offset=1)
    check(q.compile(POSTGRES) == ('SELECT "name" FROM "people" WHERE ("age" > $1 OR NOT ("dept" = $2)) '
                                  'ORDER BY "age" DESC LIMIT $3 OFFSET $4', [30, "eng", 2, 1]),
          f"existing rendering changed: {q.compile(POSTGRES)}")
    check(run(q) == [("bob",), ("fay",)], f"existing query result {run(q)}")

    # --- IN / NOT IN ----------------------------------------------------------
    c = age.in_([31, 45, 99])
    check(Select("people").where(c).compile(SQLITE) == ('SELECT * FROM "people" WHERE "age" IN (?, ?, ?)', [31, 45, 99]),
          f"sqlite IN rendering {Select('people').where(c).compile(SQLITE)}")
    q = P.columns("name").where(dept == "eng").where(age.in_([31, 45, 23])).where(name != "eve")
    check(q.compile(POSTGRES) == ('SELECT "name" FROM "people" WHERE "dept" = $1 AND "age" IN ($2, $3, $4) AND "name" <> $5',
                                  ["eng", 31, 45, 23, "eve"]), f"postgres IN numbering {q.compile(POSTGRES)}")
    check(sorted(run(q)) == [("ann",), ("bob",)], "IN result")
    q2 = P.columns("name").where(name.not_in(["ann", "bob"]) & (age < 40)).order_by("name")
    check(q2.compile(POSTGRES)[0].endswith('WHERE ("name" NOT IN ($1, $2) AND "age" < $3) ORDER BY "name"'),
          f"NOT IN rendering {q2.compile(POSTGRES)[0]}")
    check(run(q2) == [("cid",), ("eve",), ("fay",), ('q"t',)], f"NOT IN result {run(q2)}")
    check(P.where(age.in_([])).compile(POSTGRES) == ('SELECT * FROM "people" WHERE 1 = 0', []), "empty IN -> 1 = 0")
    check(P.where(age.not_in(())).compile(SQLITE) == ('SELECT * FROM "people" WHERE 1 = 1', []), "empty NOT IN -> 1 = 1")
    check(len(run(P.where(age.not_in([])))) == 7 and run(P.where(age.in_([]))) == [], "empty lists execute")
    gen = P.columns("name").where(name.in_(x for x in ["dee", "fay"]))
    first, second = gen.compile(POSTGRES), gen.compile(POSTGRES)
    check(first == second == ('SELECT "name" FROM "people" WHERE "name" IN ($1, $2)', ["dee", "fay"]),
          f"generator must be read once at call time: {first} / {second}")
    vals = ["ann"]
    frozen = P.where(name.in_(vals))
    vals.append("bob")
    check(frozen.compile(SQLITE)[1] == ["ann"], "later list mutation must not change the condition")
    check(run(P.columns("name").where(~name.in_(["ann", "bob", "cid", "dee", "eve"])).order_by("name")) == [("fay",), ('q"t',)],
          "~IN works")

    # --- NULL comparisons ---------------------------------------------------
    check(P.where(boss == None).compile(POSTGRES) == ('SELECT * FROM "people" WHERE "boss" IS NULL', []),  # noqa: E711
          f"== None {P.where(boss == None).compile(POSTGRES)}")  # noqa: E711
    check(P.where(boss != None).compile(SQLITE) == ('SELECT * FROM "people" WHERE "boss" IS NOT NULL', []),  # noqa: E711
          "!= None")
    check(P.where(boss.is_null()).compile(SQLITE) == P.where(boss == None).compile(SQLITE), "is_null()")  # noqa: E711
    check(P.where(boss.is_not_null()).compile(SQLITE)[0].endswith('"boss" IS NOT NULL'), "is_not_null()")
    q = P.columns("name").where((boss == None) | (age == 23)).where(dept != "hr").order_by("name")  # noqa: E711
    check(q.compile(POSTGRES) == ('SELECT "name" FROM "people" WHERE ("boss" IS NULL OR "age" = $1) AND "dept" <> $2 '
                                  'ORDER BY "name"', [23, "hr"]), f"NULL numbering {q.compile(POSTGRES)}")
    check(run(q) == [("ann",), ("dee",), ("eve",)], f"NULL result {run(q)}")
    check(raises(TypeError, lambda: age < None) and raises(TypeError, lambda: age >= None)
          and raises(TypeError, lambda: name.like(None)), "ordering/like with None -> TypeError")

    # --- COUNT ----------------------------------------------------------------
    check(P.columns(count()).compile(SQLITE) == ('SELECT COUNT(*) FROM "people"', []), "COUNT(*)")
    check(P.columns(count("boss")).compile(SQLITE) == ('SELECT COUNT("boss") FROM "people"', []), "COUNT(col) from str")
    check(run(P.columns(count("boss"), count(Col("age")))) == [(5, 7)], "COUNT executes")

    # --- GROUP BY / HAVING ----------------------------------------------------
    base = P.columns("dept", count()).where(age > 20)
    g = base.group_by("dept").having(count() >= 2).having(count("boss") != 0).order_by(count(), desc=True).order_by("dept").limit(5, offset=0)
    sql, params = g.compile(POSTGRES)
    check(sql == ('SELECT "dept", COUNT(*) FROM "people" WHERE "age" > $1 GROUP BY "dept" '
                  'HAVING COUNT(*) >= $2 AND COUNT("boss") <> $3 ORDER BY COUNT(*) DESC, "dept" LIMIT $4 OFFSET $5'),
          f"GROUP BY/HAVING rendering: {sql}")
    check(params == [20, 2, 0, 5, 0], f"params must follow placeholder order: {params}")
    check(run(g) == [("eng", 3), ("hr", 2), ("ops", 2)], f"grouped result {run(g)}")
    check(base.compile(SQLITE) == ('SELECT "dept", COUNT(*) FROM "people" WHERE "age" > ?', [20]),
          "group_by/having/order_by must not modify the receiver")
    g2 = base.group_by(Col("dept")).having(count().in_([3]))
    check(run(g2) == [("eng", 3)], "HAVING with count().in_ executes")
    check(g.compile(SQLITE) == g.compile(SQLITE), "compiling twice gives the same result")
    h1 = base.group_by("dept")
    a1 = h1.having(count() > 2)
    a2 = h1.having(count() < 3)
    check(run(a1) == [("eng", 3)] and sorted(run(a2)) == [("hr", 2), ("ops", 2)], "branches from a shared builder are independent")
    check(h1.compile(SQLITE)[0].endswith('GROUP BY "dept"'), "shared builder unchanged by having()")
    gg = P.columns("dept", "boss", count()).group_by("dept").group_by("boss").having(count() == 1).having(boss == None)  # noqa: E711
    sql, params = gg.compile(POSTGRES)
    check(sql.endswith('GROUP BY "dept", "boss" HAVING COUNT(*) = $1 AND "boss" IS NULL') and params == [1],
          f"repeated group_by/having: {sql} {params}")
    check(sorted(run(gg)) == [("eng", None, 1), ("ops", None, 1)], f"repeated group_by result {run(gg)}")
    check(raises(ValueError, P.having(count() > 1).compile), "HAVING without GROUP BY -> ValueError")
    check(run(P.columns("dept").group_by("dept").order_by("dept")) == [("eng",), ("hr",), ("ops",)], "group_by alone")
    check(P.columns('q"x').compile(POSTGRES)[0] == 'SELECT "q""x" FROM "people"', "quoting unchanged")
    print(f"OK {N} checks")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
