import ast, datetime, os, random, signal, sys, time

FAILS, N = [], [0]


def check(cond, label):
    N[0] += 1
    if not cond:
        FAILS.append(label)


def _timeout(*_):
    print('FAIL: timeout')
    os._exit(2)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(20)

PATH = 'caldate.py'
if not os.path.exists(PATH):
    print('FAIL: caldate.py missing')
    sys.exit(1)
for node in ast.walk(ast.parse(open(PATH, encoding='utf-8').read())):
    if isinstance(node, (ast.Import, ast.ImportFrom)):
        print('FAIL: caldate.py must not import anything')
        sys.exit(1)
    if isinstance(node, ast.Name) and node.id in ('eval', 'exec', '__import__'):
        print(f'FAIL: forbidden builtin {node.id}')
        sys.exit(1)

try:
    import caldate as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)


def run(fn, *args):
    try:
        return ('ok', getattr(M, fn)(*args))
    except ValueError:
        return ('ValueError',)
    except Exception as e:  # noqa: BLE001
        return ('exc', type(e).__name__, str(e)[:80])


def iso(d):
    return d.isoformat()


rng = random.Random(20261207)
LO, HI = datetime.date(1, 1, 1).toordinal(), datetime.date(9999, 12, 31).toordinal()


def rdate(lo=LO, hi=HI):
    return datetime.date.fromordinal(rng.randint(lo, hi))


# parse / validation
for s, want in [('2000-02-29', (2000, 2, 29)), ('0001-01-01', (1, 1, 1)), ('9999-12-31', (9999, 12, 31)),
                ('2024-04-30', (2024, 4, 30))]:
    check(run('parse', s) == ('ok', want), f'parse({s!r}) -> {run("parse", s)}')
for s in ['1900-02-29', '2100-02-29', '2023-02-29', '0000-01-01', '2024-13-01', '2024-00-10', '2024-04-31',
          '2024-2-03', ' 2024-02-03', '2024-02-03 ', '２０２４-01-01', '2024-01-0١', '2024/01/01', '+024-01-01',
          '2024-01-00', '20240-01-01']:
    check(run('parse', s) == ('ValueError',), f'parse({s!r}) should raise ValueError, got {run("parse", s)}')
check(run('add_days', '2023-02-29', 1) == ('ValueError',), 'add_days on invalid date')
check(run('iso_week', '1900-02-29') == ('ValueError',), 'iso_week on invalid date')

# weekday
check(run('weekday', '0001-01-01') == ('ok', 0), 'weekday 0001-01-01')
check(run('weekday', '9999-12-31') == ('ok', 4), 'weekday 9999-12-31')
check(run('weekday', '1900-03-01') == ('ok', 3), 'weekday 1900-03-01')
bad = [d for d in (rdate() for _ in range(400)) if run('weekday', iso(d)) != ('ok', d.weekday())]
check(not bad, f'weekday wrong for {bad[:3]}')

# add_days / days_between
bad = []
for _ in range(400):
    d = rdate()
    n = rng.randint(LO - d.toordinal(), HI - d.toordinal())
    if run('add_days', iso(d), n) != ('ok', iso(datetime.date.fromordinal(d.toordinal() + n))):
        bad.append((iso(d), n))
check(not bad, f'add_days wrong for {bad[:3]}')
check(run('add_days', '9999-12-31', 1) == ('ValueError',), 'add_days past 9999-12-31')
check(run('add_days', '0001-01-01', -1) == ('ValueError',), 'add_days before 0001-01-01')
check(run('add_days', '0001-01-01', HI - 1) == ('ok', '9999-12-31'), 'add_days full range')
check(run('add_days', '1900-02-28', 1) == ('ok', '1900-03-01'), 'add_days 1900 not leap')
check(run('add_days', '2000-02-28', 1) == ('ok', '2000-02-29'), 'add_days 2000 leap')
bad = []
for _ in range(300):
    a, b = rdate(), rdate()
    if run('days_between', iso(a), iso(b)) != ('ok', (b - a).days):
        bad.append((iso(a), iso(b)))
check(not bad, f'days_between wrong for {bad[:3]}')


# add_months
def ref_add_months(d, n):
    t = d.year * 12 + d.month - 1 + n
    y, m = divmod(t, 12)
    m += 1
    if not 1 <= y <= 9999:
        return ('ValueError',)
    last = (datetime.date(y + (m == 12), m % 12 + 1, 1) - datetime.timedelta(days=1)).day if y < 9999 or m < 12 else 31
    return ('ok', iso(datetime.date(y, m, min(d.day, last))))


for s, n, want in [('2024-01-31', 1, '2024-02-29'), ('2024-01-31', 2, '2024-03-31'), ('2023-01-31', 1, '2023-02-28'),
                   ('2024-03-31', -1, '2024-02-29'), ('2023-01-15', -13, '2021-12-15'), ('2024-05-31', 0, '2024-05-31'),
                   ('2100-01-29', 1, '2100-02-28'), ('2000-01-30', 1, '2000-02-29'), ('0001-12-31', -11, '0001-01-31')]:
    check(run('add_months', s, n) == ('ok', want), f'add_months({s!r}, {n}) -> {run("add_months", s, n)}, want {want}')
check(run('add_months', '0001-01-31', -1) == ('ValueError',), 'add_months before year 1')
check(run('add_months', '9999-12-01', 1) == ('ValueError',), 'add_months after year 9999')
bad = []
for _ in range(400):
    d = rdate()
    n = rng.randint(-200, 200)
    if run('add_months', iso(d), n) != ref_add_months(d, n):
        bad.append((iso(d), n))
check(not bad, f'add_months wrong for {bad[:3]}')

# iso_week
for s, want in [('2021-01-01', (2020, 53, 5)), ('2024-12-30', (2025, 1, 1)), ('2026-12-31', (2026, 53, 4)),
                ('2027-01-03', (2026, 53, 7)), ('0001-01-01', (1, 1, 1)), ('9999-12-31', (9999, 52, 5)),
                ('2008-12-29', (2009, 1, 1)), ('2010-01-03', (2009, 53, 7))]:
    check(run('iso_week', s) == ('ok', want), f'iso_week({s!r}) -> {run("iso_week", s)}, want {want}')
bad = []
for _ in range(500):
    d = rdate()
    if run('iso_week', iso(d)) != ('ok', tuple(d.isocalendar())):
        bad.append(iso(d))
for y in range(1990, 2040):
    for d in (datetime.date(y, 1, k) for k in range(1, 5)):
        if run('iso_week', iso(d)) != ('ok', tuple(d.isocalendar())):
            bad.append(iso(d))
    for d in (datetime.date(y, 12, k) for k in range(28, 32)):
        if run('iso_week', iso(d)) != ('ok', tuple(d.isocalendar())):
            bad.append(iso(d))
check(not bad, f'iso_week wrong for {bad[:3]}')


# nth_weekday
def ref_nth(y, m, wd, n):
    days = [datetime.date(y, m, k) for k in range(1, 32) if _valid(y, m, k)]
    hits = [d for d in days if d.weekday() == wd]
    idx = n - 1 if n > 0 else len(hits) + n
    return ('ok', iso(hits[idx])) if 0 <= idx < len(hits) else ('ok', None)


def _valid(y, m, k):
    try:
        datetime.date(y, m, k)
        return True
    except ValueError:
        return False


for args, want in [((2024, 12, 1, -1), '2024-12-31'), ((2021, 2, 0, 5), None), ((2024, 2, 3, 5), '2024-02-29'),
                   ((2026, 11, 6, 1), '2026-11-01'), ((2026, 11, 6, -5), '2026-11-01'), ((2026, 11, 1, -5), None),
                   ((1900, 2, 3, -1), '1900-02-22')]:
    check(run('nth_weekday', *args) == ('ok', want), f'nth_weekday{args} -> {run("nth_weekday", *args)}, want {want}')
for args in [(2024, 1, 0, 0), (2024, 1, 0, 6), (2024, 1, 0, -6), (2024, 1, 7, 1), (2024, 13, 0, 1), (0, 1, 0, 1)]:
    check(run('nth_weekday', *args) == ('ValueError',), f'nth_weekday{args} should raise ValueError')
bad = []
for _ in range(300):
    y, m, wd, n = rng.randint(1, 9999), rng.randint(1, 12), rng.randint(0, 6), rng.choice([1, 2, 3, 4, 5, -1, -2, -3, -4, -5])
    if run('nth_weekday', y, m, wd, n) != ref_nth(y, m, wd, n):
        bad.append((y, m, wd, n))
check(not bad, f'nth_weekday wrong for {bad[:3]}')


# business_days
def ref_bd(a, b, hol):
    if b < a:
        return -ref_bd(b, a, hol)
    hs = {datetime.date.fromisoformat(h) for h in hol}
    return sum(1 for o in range(a.toordinal(), b.toordinal())
               if datetime.date.fromordinal(o).weekday() < 5 and datetime.date.fromordinal(o) not in hs)


for a, b, hol, want in [('2024-12-02', '2024-12-09', (), 5), ('2024-12-09', '2024-12-02', (), -5),
                        ('2024-12-02', '2024-12-09', ('2024-12-07',), 5), ('2024-12-02', '2024-12-09', ('2024-12-04', '2024-12-04'), 4),
                        ('2024-12-02', '2024-12-09', ('2024-12-09', '2025-01-01'), 5), ('2024-12-04', '2024-12-04', (), 0),
                        ('2024-12-07', '2024-12-09', (), 0), ('2024-12-09', '2024-12-02', ('2024-12-02',), -4)]:
    check(run('business_days', a, b, hol) == ('ok', want), f'business_days({a}, {b}, {hol}) -> {run("business_days", a, b, hol)}, want {want}')
check(run('business_days', '2024-01-01', '2024-02-01', ['2024-02-30']) == ('ValueError',), 'business_days invalid holiday')
check(run('business_days', '2024-01-01', '2024-02-01') == ('ok', 23), 'business_days default holidays')
bad = []
for _ in range(150):
    a = rdate()
    b = datetime.date.fromordinal(min(HI, max(LO, a.toordinal() + rng.randint(-60, 60))))
    hol = [iso(datetime.date.fromordinal(min(HI, max(LO, a.toordinal() + rng.randint(-70, 70))))) for _ in range(rng.randint(0, 6))]
    if run('business_days', iso(a), iso(b), hol) != ('ok', ref_bd(a, b, hol)):
        bad.append((iso(a), iso(b), hol))
check(not bad, f'business_days wrong for {bad[:2]}')
t0 = time.perf_counter()
got = run('business_days', '0001-01-01', '9999-12-31')
elapsed = time.perf_counter() - t0
total = HI - LO
q, r = divmod(total, 7)
check(got == ('ok', 5 * q + min(r, 5)), f'business_days full range -> {got}')
check(elapsed < 0.5, f'business_days full range took {elapsed:.2f}s (must not walk day by day)')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
