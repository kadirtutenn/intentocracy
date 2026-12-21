import ast, os, signal, sys
from fractions import Fraction as F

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

PATH = 'exprcalc.py'
if not os.path.exists(PATH):
    print('FAIL: exprcalc.py missing')
    sys.exit(1)
for node in ast.walk(ast.parse(open(PATH, encoding='utf-8').read())):
    mods = [a.name for a in node.names] if isinstance(node, ast.Import) else \
        [node.module or '.'] if isinstance(node, ast.ImportFrom) else []
    for m in mods:
        if m.split('.')[0] != 'fractions':
            print(f'FAIL: forbidden import {m}')
            sys.exit(1)
    if isinstance(node, ast.Name) and node.id in ('eval', 'exec', 'compile', '__import__'):
        print(f'FAIL: forbidden builtin {node.id}')
        sys.exit(1)

try:
    import exprcalc as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)


def run(src):
    try:
        r = M.evaluate(src)
    except M.ExprError as e:
        return ('err', getattr(e, 'pos', None))
    except Exception as e:  # noqa: BLE001
        return ('exc', type(e).__name__)
    return ('ok', r, type(r).__name__)


VALUES = [
    ('1+2*3', 7), ('2^3^2', 512), ('-2^2', -4), ('2^-2', F(1, 4)), ('(-2)^2', 4),
    ('--3', 3), ('+-+1', -1), ('2*-3', -6), ('0.1+0.2', F(3, 10)), ('007.50', F(15, 2)),
    ('1/3*3', 1), ('10-4-3', 3), ('64/4/2', 8), ('2^-2^2', F(1, 16)), ('-2^-2', F(-1, 4)),
    ('round(2.5)', 3), ('round(-2.5)', -3), ('round(0.5)', 1), ('round(-0.4)', 0),
    ('round(2.675, 2)', F(67, 25)), ('round(-2.675, 2)', F(-67, 25)),
    ('round(1250, -2)', 1300), ('round(-1250,-2)', -1300), ('round(1249.9, -2)', 1200),
    ('round(7/3, 1)', F(23, 10)), ('floor(-1.5)', -2), ('ceil(-1.5)', -1), ('floor(3)', 3),
    ('ceil(2.0001)', 3), ('min(3, 1/2, 2)', F(1, 2)), ('max(-1)', -1), ('max(1, 2^-1, 3/2)', F(3, 2)),
    ('abs(-7/2)', F(7, 2)), ('abs (3)', 3), ('0^0', 1), (' \t1 + 1\t', 2), ('(2^10)^-1', F(1, 1024)),
    ('2^(4/2)', 4), ('-3^2*2', -18), ('2^1000/2^999', 2), ('1-(-2)', 3),
]
for src, want in VALUES:
    got = run(src)
    check(got[0] == 'ok' and got[1] == want and got[2] == 'Fraction',
          f'evaluate({src!r}) -> {got}, want Fraction {want}')

ERRORS = [
    ('1/0', 1), ('1/(2-2)', 1), ('2^0.5', 1), ('0^-1', 1), ('2^1001', 1), ('2^-1001', 1),
    ('1^2000', 1), ('1/0)', 3), ('foo(1/0)', 0), ('1/0 + 2^0.5', 1), ('2^0.5 + 1/0', 1),
    ('max(1/0, 2^0.5)', 5), ('max(2^0.5, 1/0)', 5), ('abs(1,2)', 0), ('min()', 4), ('abs(1, 2', 8),
    ('2(3)', 1), ('2 3', 2), ('1.', 2), ('1.x', 2), ('2 1.', 2), ('.5', 0), ('1.2.3', 3), ('', 0),
    ('   ', 3), ('(1+2', 4), ('1+2)', 3), ('1 # 2', 2), ('1) #', 1), ('Abs(1)', 0), ('pi', 2),
    ('pi*2', 2), ('round(1, 0.5)', 0), ('1+', 2), ('()', 1), ('2^', 2), ('--', 2),
    ('1/0 + foo(1)', 6), ('1 + round(2,3,4)', 4), ('x(1', 0), ('2^^3', 2),
]
for src, want in ERRORS:
    got = run(src)
    check(got == ('err', want), f'evaluate({src!r}) -> {got}, want ExprError pos {want}')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
