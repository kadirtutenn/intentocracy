import ast, os, random, signal, sys, time
from datetime import date, datetime as D, timedelta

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

PATH = 'cronnext.py'
if not os.path.exists(PATH):
    print('FAIL: cronnext.py missing')
    sys.exit(1)
for node in ast.walk(ast.parse(open(PATH, encoding='utf-8').read())):
    mods = [a.name for a in node.names] if isinstance(node, ast.Import) else \
        [node.module or '.'] if isinstance(node, ast.ImportFrom) else []
    for m in mods:
        if m != 'datetime':
            print(f'FAIL: forbidden import {m}')
            sys.exit(1)
    if isinstance(node, ast.Name) and node.id in ('eval', 'exec', '__import__'):
        print(f'FAIL: forbidden builtin {node.id}')
        sys.exit(1)

try:
    import cronnext as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)

SLOW = []


def run(expr, after):
    t0 = time.perf_counter()
    try:
        r = ('ok', M.next_fire(expr, after))
    except ValueError:
        r = ('ValueError',)
    except Exception as e:  # noqa: BLE001
        r = ('exc', type(e).__name__, str(e)[:80])
    dt = time.perf_counter() - t0
    if dt > 0.5:
        SLOW.append((expr, str(after), round(dt, 2)))
    return r


MON = D(2026, 12, 7)  # a Monday
CASES = [
    ('* * * * *', D(2026, 12, 7, 10, 0, 30), D(2026, 12, 7, 10, 1)),
    ('* * * * *', D(2026, 12, 7, 10, 0), D(2026, 12, 7, 10, 1)),
    ('*/15 * * * *', D(2026, 12, 7, 10, 50), D(2026, 12, 7, 11, 0)),
    ('5-55/20 * * * *', D(2026, 12, 7, 10, 26), D(2026, 12, 7, 10, 45)),
    ('0-5/10 * * * *', D(2026, 12, 7, 10, 0), D(2026, 12, 7, 11, 0)),
    ('0 0 29 2 *', D(2097, 3, 1), D(2104, 2, 29)),
    ('0 0 30 2 *', MON, None),
    ('0 0 31 4 *', MON, None),
    ('0 0 31 * *', D(2026, 1, 31), D(2026, 3, 31)),
    ('0 9 * * MON-FRI', D(2026, 12, 4, 9, 0), D(2026, 12, 7, 9, 0)),
    ('0 0 13 * FRI', MON, D(2026, 12, 11)),
    ('0 0 13 * FRI', D(2026, 12, 11), D(2026, 12, 13)),
    ('0 0 */2 * MON', MON, D(2026, 12, 21)),
    ('0 0 1-31/2 * MON', MON, D(2026, 12, 9)),
    ('0 0 1-31/2 * MON', D(2026, 12, 13), D(2026, 12, 14)),
    ('0 0 * * 7', MON, D(2026, 12, 13)),
    ('0 0 * * 5-7', MON, D(2026, 12, 11)),
    ('0 0 * * sun', MON, D(2026, 12, 13)),
    ('0 0 * * */2', MON, D(2026, 12, 8)),
    ('0 0 * * 1/3', MON, D(2026, 12, 10)),
    ('0 0 * * 1/3', D(2026, 12, 11), D(2026, 12, 13)),
    ('0 0 * * Mon/2', MON, D(2026, 12, 9)),
    ('0 12 * JAN,jul *', MON, D(2027, 1, 1, 12)),
    ('0 12 * jun-AUG *', MON, D(2027, 6, 1, 12)),
    ('30 4 1/10 * *', D(2026, 12, 21, 4, 30), D(2026, 12, 31, 4, 30)),
    ('@hourly', D(2026, 12, 7, 10, 0), D(2026, 12, 7, 11, 0)),
    ('@weekly', MON, D(2026, 12, 13)),
    ('@yearly', MON, D(2027, 1, 1)),
    ('@annually', MON, D(2027, 1, 1)),
    ('@monthly', MON, D(2027, 1, 1)),
    ('@midnight', D(2026, 12, 7, 23, 59, 59), D(2026, 12, 8)),
    ('@daily', MON, D(2026, 12, 8)),
    (' \t0   0  1 1 *  ', MON, D(2027, 1, 1)),
    ('59 23 31 12 *', D(2026, 12, 31, 23, 59), D(2027, 12, 31, 23, 59)),
    ('* * * * *', D(9999, 12, 31, 23, 59), None),
    ('* * * * *', D(9999, 12, 31, 23, 58, 59, 999999), D(9999, 12, 31, 23, 59)),
    ('0 0 1 1 *', D(9999, 6, 1), None),
    ('0 0 29 2 MON', D(2026, 12, 8), D(2027, 2, 1)),
    ('0 0 29 2 *', D(2096, 2, 29), D(2104, 2, 29)),
    ('7,3,59 */6 * * *', D(2026, 12, 7, 6, 4), D(2026, 12, 7, 6, 7)),
    ('0 0 * 2 0', D(2026, 12, 7), D(2027, 2, 7)),
]
for expr, after, want in CASES:
    got = run(expr, after)
    check(got == ('ok', want), f'next_fire({expr!r}, {after}) -> {got}, want {want}')

BAD = ['* * * *', '* * * * * *', '60 * * * *', '* 24 * * *', '* * 0 * *', '* * 32 * *', '* * * 13 *', '* * * 0 *',
       '* * * * 8', '*/0 * * * *', '5-1 * * * *', '* * * * SAT-SUN', '1,,2 * * * *', '1, * * * *',
       'MON * * * *', '* * * JANUARY *', '* * * * 1/MON', '@reboot', '@Daily', '', '-5 * * * *', '* * * * 1-',
       '1.5 * * * *', '* * * * ７', '*/ * * * *', '1-2-3 * * * *', '* * 1-JAN * *']
for expr in BAD:
    got = run(expr, MON)
    check(got == ('ValueError',), f'next_fire({expr!r}) -> {got}, want ValueError')


# randomised comparison against an independent brute-force search
rng = random.Random(7)


def gen(lo, hi, names=None, dow=False):
    kind = rng.randint(0, 5)
    if kind == 0:
        return '*', set(range(lo, hi + 1))
    if kind == 1:
        s = rng.randint(2, 7)
        return f'*/{s}', set(range(lo, hi + 1, s))
    if kind == 2:
        vals = rng.sample(range(lo, hi + 1), rng.randint(1, 3))
        return ','.join(map(str, vals)), set(vals)
    a = rng.randint(lo, hi)
    b = rng.randint(a, hi)
    if kind == 3:
        return f'{a}-{b}', set(range(a, b + 1))
    s = rng.randint(1, 4)
    if kind == 4:
        return f'{a}-{b}/{s}', set(range(a, b + 1, s))
    return f'{a}/{s}', set(range(a, hi + 1, s))


def brute(sets, restricted, after):
    mins, hours, doms, months, dows = sets
    dows = {0 if d == 7 else d for d in dows}
    day = after.date()
    while day.year < after.year + 9:
        if day.month in months:
            a, b = day.day in doms, day.isoweekday() % 7 in dows
            if (a or b) if all(restricted) else (a and b):
                for h in sorted(hours):
                    for m in sorted(mins):
                        t = D(day.year, day.month, day.day, h, m)
                        if t > after:
                            return t
        day += timedelta(days=1)
    return None


bad = []
for _ in range(120):
    fields = [gen(0, 59), gen(0, 23), gen(1, 31), gen(1, 12), gen(0, 7)]
    expr = ' '.join(f[0] for f in fields)
    restricted = (not fields[2][0].startswith('*'), not fields[4][0].startswith('*'))
    after = D(2026, 1, 1) + timedelta(minutes=rng.randint(0, 3 * 365 * 1440))
    want = brute([f[1] for f in fields], restricted, after)
    got = run(expr, after)
    if got != ('ok', want):
        bad.append((expr, str(after), got, want))
check(not bad, f'random expressions wrong: {bad[:2]}')
check(not SLOW, f'calls slower than 0.5s: {SLOW[:3]}')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
