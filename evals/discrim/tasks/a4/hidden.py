import ast, json, math, os, random, signal, sys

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

PATH = 'jsonparse.py'
if not os.path.exists(PATH):
    print('FAIL: jsonparse.py missing')
    sys.exit(1)
for node in ast.walk(ast.parse(open(PATH, encoding='utf-8').read())):
    if isinstance(node, (ast.Import, ast.ImportFrom)):
        print('FAIL: jsonparse.py must not import anything')
        sys.exit(1)
    if isinstance(node, ast.Name) and node.id in ('eval', 'exec', '__import__'):
        print(f'FAIL: forbidden builtin {node.id}')
        sys.exit(1)

try:
    import jsonparse as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)

check(issubclass(M.JSONError, ValueError), 'JSONError must subclass ValueError')


def run(text):
    try:
        return ('ok', M.parse(text))
    except M.JSONError as e:
        return ('err', getattr(e, 'pos', None), getattr(e, 'line', None), getattr(e, 'col', None))
    except BaseException as e:  # noqa: BLE001
        return ('exc', type(e).__name__)


def same(a, b):
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        return list(a) == list(b) and all(same(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    if isinstance(a, float) and math.isnan(a):
        return math.isnan(b)
    return a == b


OK = [
    ('0', 0), ('-0', 0), ('-12', -12), ('1.5', 1.5), ('1E2', 100.0), ('1e-2', 0.01), ('-0.0', -0.0),
    ('1e400', float('inf')), ('1' * 300, int('1' * 300)), (' \t\r\n true \n', True), ('null', None),
    ('"\\u00e9\\u00E9"', 'éé'), ('"\\ud83d\\ude00"', '\U0001F600'), ('"\\uD834\\uDD1E"', '\U0001D11E'),
    ('"\\"\\\\\\/\\b\\f\\n\\r\\t"', '"\\/\b\f\n\r\t'), ('"\U0001F600\x7f "', '\U0001F600\x7f '),
    ('{"b":1,"a":[1,{"c":null}],"":false}', {'b': 1, 'a': [1, {'c': None}], '': False}),
    ('[]', []), ('{}', {}), ('[ ]', []), ('{ }', {}), ('[[[]]]', [[[]]]),
    ('{"a":1,"A":2}', {'a': 1, 'A': 2}), ('[' * 200 + ']' * 200, None),
]
for text, want in OK:
    got = run(text)
    if want is None and text.startswith('['):
        check(got[0] == 'ok', f'200-deep nesting must parse, got {got}')
        continue
    check(got[0] == 'ok' and same(got[1], want), f'parse({text[:40]!r}) -> {str(got)[:80]}, want {want!r}')
check(run('-0.0')[0] == 'ok' and math.copysign(1, run('-0.0')[1]) == -1, '-0.0 keeps its sign as float')

ERR = [
    ('', 0), ('  ', 2), ('01', 1), ('[01]', 2), ('-01', 2), ('-a', 1), ('-', 1), ('1.', 2), ('1.e5', 2),
    ('1e', 2), ('1e+', 3), ('1ex', 2), ('.5', 0), ('+1', 0), ('tru', 3), ('trux', 3), ('nul l', 3), ('True', 0),
    ('truefalse', 4), ('1 2', 2), ('[1,]', 3), ('[,1]', 1), ('[1 2]', 3), ('{"a":1,}', 7), ('{"a" 1}', 5),
    ('{,}', 1), ('{1:2}', 1), ('{"a":}', 5), ('"abc', 4), ('"a\\', 3), ('"\\x"', 2), ('"\\u12G4"', 5),
    ('"\\u12', 5), ('"a\nb"', 2), ('"\x00"', 1), ('"\x1f"', 1), ('  1', 0), ('﻿1', 0), ('\x0c1', 0),
    ('[1]x', 3), ('１', 0), ('[1,2', 4), ('{"a":1', 6), ("{'a':1}", 1), ('[1,\n  ]', 6), ('NaN', 0),
    ('-Infinity', 1), ('1.5e+-3', 5),
]
for text, want in ERR:
    got = run(text)
    check(got[:2] == ('err', want), f'parse({text!r}) -> {got}, want JSONError pos {want}')

SPECIAL = [
    ('"\\uD800"', 1), ('"\\uD800\\u0041"', 1), ('"\\uD800\\u00G1"', 1), ('"\\uD800', 1), ('"ab\\uDC00"', 3),
    ('"\\uDBFF\\uDBFF"', 1), ('["x","\\udc00\\ud800"]', 6), ('"\\uD800\\uDC00\\uDC00"', 13),
    ('{"a":1,"a":2}', 7), ('{"a":1,"\\u0061":2}', 7), ('{"a":{"a":1},"b":[{"b":1}],"a":0}', 27),
    ('{"a":1,"a"', 7), ('[' * 201 + ']' * 201, 200), ('[' * 100000, 200), ('[{"a":' * 101, 600),
]
for text, want in SPECIAL:
    got = run(text)
    check(got[:2] == ('err', want), f'parse({text[:50]!r}) -> {got}, want JSONError pos {want}')

for text, want in [('[1,\n  ]', (2, 3)), ('\n\n  x', (3, 3)), ('{"a":\n1,\n"a":2}', (3, 1)), ('tru', (1, 4))]:
    got = run(text)
    check(got[0] == 'err' and got[2:] == want, f'parse({text!r}) line/col -> {got}, want {want}')

rng = random.Random(11)


def rnd(depth=0):
    k = rng.randint(0, 7 if depth < 4 else 4)
    if k == 0:
        return rng.randint(-10 ** 20, 10 ** 20)
    if k == 1:
        return rng.uniform(-1e6, 1e6) * 10 ** rng.randint(-30, 30)
    if k == 2:
        return ''.join(chr(rng.choice([rng.randint(0, 0x7f), rng.randint(0x80, 0xd7ff), rng.randint(0x10000, 0x10ffff)]))
                       for _ in range(rng.randint(0, 8)))
    if k == 3:
        return rng.choice([True, False, None])
    if k == 4:
        return rng.randint(0, 9)
    if k in (5, 6):
        return [rnd(depth + 1) for _ in range(rng.randint(0, 4))]
    return {f'k{rng.randint(0, 99)}': rnd(depth + 1) for _ in range(rng.randint(0, 4))}


bad = []
for i in range(300):
    v = rnd()
    text = json.dumps(v, ensure_ascii=bool(i % 2), indent=(2 if i % 3 == 0 else None))
    got = run(text)
    if got[0] != 'ok' or not same(got[1], json.loads(text)):
        bad.append(text[:60])
check(not bad, f'random documents parsed wrongly: {bad[:2]}')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
