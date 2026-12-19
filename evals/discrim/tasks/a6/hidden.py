import ast, decimal, os, random, signal, sys
from decimal import Decimal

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

PATH = 'bigdec.py'
if not os.path.exists(PATH):
    print('FAIL: bigdec.py missing')
    sys.exit(1)
for node in ast.walk(ast.parse(open(PATH, encoding='utf-8').read())):
    if isinstance(node, (ast.Import, ast.ImportFrom)):
        print('FAIL: bigdec.py must not import anything')
        sys.exit(1)
    if isinstance(node, ast.Name) and node.id in ('float', 'eval', 'exec', '__import__'):
        print(f'FAIL: forbidden builtin {node.id}')
        sys.exit(1)
    if isinstance(node, ast.Constant) and isinstance(node.value, float):
        print('FAIL: float literal used')
        sys.exit(1)

try:
    import bigdec as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)


def run(fn, *args):
    try:
        return ('ok', getattr(M, fn)(*args))
    except ValueError:
        return ('ValueError',)
    except ZeroDivisionError:
        return ('ZeroDivisionError',)
    except Exception as e:  # noqa: BLE001
        return ('exc', type(e).__name__, str(e)[:80])


def canon(d):
    if d == 0:
        return '0'
    s = format(d, 'f')
    if '.' in s:
        s = s.rstrip('0').rstrip('.')
    return s


EXPECT = [
    ('normalize', ('-0.000',), '0'), ('normalize', ('1.2300e2',), '123'), ('normalize', ('1e-3',), '0.001'),
    ('normalize', ('+007.10',), '7.1'), ('normalize', ('.5',), '0.5'), ('normalize', ('5.',), '5'),
    ('normalize', ('-.5E+1',), '-5'), ('normalize', ('0e5',), '0'), ('normalize', ('1E3',), '1000'),
    ('normalize', ('-0',), '0'), ('normalize', ('1e1000',), '1' + '0' * 1000), ('normalize', ('12.5e-1000',), '0.' + '0' * 998 + '125'),
    ('compare', ('1.0', '1'), 0), ('compare', ('-0', '0'), 0), ('compare', ('-1e-5', '0'), -1), ('compare', ('2', '10'), -1),
    ('compare', ('-2', '-10'), 1),
    ('add', ('1', '1e-30', 10), '1'), ('add', ('0.1', '0.2', 5), '0.3'), ('sub', ('1', '1', 3), '0'),
    ('sub', ('0.0', '0', 3), '0'), ('add', ('9.99', '0', 2), '10'), ('add', ('99.5', '0', 2), '100'),
    ('add', ('98.5', '0', 2), '98'), ('add', ('-2.5', '0', 1), '-2'), ('add', ('-3.5', '0', 1), '-4'),
    ('add', ('0.125', '0', 2), '0.12'), ('add', ('0.12500001', '0', 2), '0.13'), ('sub', ('-1', '-1e-40', 3), '-1'),
    ('add', ('123456', '0', 3), '123000'), ('sub', ('1e-3', '1', 4), '-0.999'),
    ('div', ('1', '3', 5), '0.33333'), ('div', ('2', '3', 5), '0.66667'), ('div', ('1', '8', 2), '0.12'),
    ('div', ('3', '8', 2), '0.38'), ('div', ('-1', '8', 2), '-0.12'), ('div', ('0', '5', 3), '0'),
    ('div', ('1e10', '3', 3), '3330000000'), ('div', ('1', '7', 20), '0.14285714285714285714'),
    ('div', ('1', '-0.0004', 3), '-2500'), ('div', ('2.5', '1e999', 1), '0.' + '0' * 998 + '2'),
    ('div', ('100000000000000000000000000001', '200000000000000000000000000000', 1), '0.5'),
    ('div', ('100000000000000000000000000001', '400000000000000000000000000000', 1), '0.3'),
    ('mul', ('1.5', '1.5', 2), '2.2'), ('mul', ('1.5', '1.7', 2), '2.6'), ('mul', ('-1.5', '1.5', 2), '-2.2'),
    ('mul', ('1e1000', '1e1000', 1), '1' + '0' * 2000), ('mul', ('0', '-5', 3), '0'),
    ('sqrt', ('6.25', 1), '2'), ('sqrt', ('6.2500000000000000000000001', 1), '3'), ('sqrt', ('2', 10), '1.414213562'),
    ('sqrt', ('0', 5), '0'), ('sqrt', ('-0', 5), '0'), ('sqrt', ('12.25', 2), '3.5'), ('sqrt', ('0.0625', 1), '0.2'),
    ('sqrt', ('0.1225', 1), '0.4'), ('sqrt', ('1e-1000', 3), '0.' + '0' * 499 + '1'), ('sqrt', ('99.99999', 2), '10'),
    ('sqrt', ('123456789012345678901234567890', 3), '351000000000000'),
    ('quantize', ('2.5', 0, 'HALF_EVEN'), '2'), ('quantize', ('3.5', 0, 'HALF_EVEN'), '4'),
    ('quantize', ('2.5', 0, 'HALF_UP'), '3'), ('quantize', ('-2.5', 0, 'HALF_UP'), '-3'),
    ('quantize', ('-2.5', 0, 'HALF_DOWN'), '-2'), ('quantize', ('-2.51', 0, 'HALF_DOWN'), '-3'),
    ('quantize', ('-2.1', 0, 'FLOOR'), '-3'), ('quantize', ('-2.1', 0, 'CEILING'), '-2'),
    ('quantize', ('2.1', 0, 'FLOOR'), '2'), ('quantize', ('2.1', 0, 'CEILING'), '3'),
    ('quantize', ('-2.9', 0, 'DOWN'), '-2'), ('quantize', ('2.1', 0, 'UP'), '3'), ('quantize', ('-2.1', 0, 'UP'), '-3'),
    ('quantize', ('-0.4', 0, 'HALF_EVEN'), '0'), ('quantize', ('-0.1', 0, 'CEILING'), '0'),
    ('quantize', ('1250', -2, 'HALF_EVEN'), '1200'), ('quantize', ('1350', -2, 'HALF_EVEN'), '1400'),
    ('quantize', ('-1250', -2, 'HALF_UP'), '-1300'), ('quantize', ('1.005', 2, 'HALF_UP'), '1.01'),
    ('quantize', ('12.3', 5, 'DOWN'), '12.3'), ('quantize', ('0.001', 2, 'UP'), '0.01'), ('quantize', ('-7', -1, 'FLOOR'), '-10'),
]
for fn, args, want in EXPECT:
    got = run(fn, *args)
    check(got == ('ok', want), f'{fn}{args} -> {str(got)[:90]}, want {want[:60] if isinstance(want, str) else want}')

ERRORS = [('normalize', (s,), 'ValueError') for s in
          ['', '+', '.', '1e', 'e5', '1.2.3', ' 1', '1 ', '--1', '1e+-2', '١', '0x10', 'inf', 'NaN', '1_000',
           '1e1001', '1e-1001', '+-1', '1e5.0']] + [
    ('div', ('1', '0', 5), 'ZeroDivisionError'), ('div', ('0', '0.000', 3), 'ZeroDivisionError'),
    ('sqrt', ('-1', 3), 'ValueError'), ('add', ('1', '2', 0), 'ValueError'), ('mul', ('1', '2', -1), 'ValueError'),
    ('div', ('1', '2', 2.0), 'ValueError'), ('quantize', ('1.5', 0, 'half_even'), 'ValueError'),
    ('quantize', ('1.5', 0, 'ROUND_HALF_EVEN'), 'ValueError'), ('add', ('1', 'x', 3), 'ValueError'),
]
for fn, args, want in ERRORS:
    got = run(fn, *args)
    check(got == (want,), f'{fn}{args} -> {got}, want {want}')

# randomised comparison with the decimal module (correctly rounded, half-even)
rng = random.Random(42)


def rnum(maxd=12):
    d = ''.join(rng.choice('0123456789') for _ in range(rng.randint(1, maxd)))
    if rng.random() < 0.5:
        k = rng.randint(0, len(d))
        d = d[:k] + '.' + d[k:]
        if d == '.':
            d = '0.'
    if rng.random() < 0.4:
        d += rng.choice('eE') + rng.choice(['', '+', '-']) + str(rng.randint(0, 12))
    return rng.choice(['', '+', '-']) + d


ctx = decimal.Context(prec=10, rounding=decimal.ROUND_HALF_EVEN, Emax=10 ** 6, Emin=-10 ** 6)
ops = {'add': lambda a, b: ctx.add(a, b), 'sub': lambda a, b: ctx.subtract(a, b),
       'mul': lambda a, b: ctx.multiply(a, b), 'div': lambda a, b: ctx.divide(a, b)}
bad = {k: [] for k in list(ops) + ['sqrt', 'quantize']}
for i in range(1500):
    op = list(ops)[i % 4]
    a, b = rnum(), rnum()
    prec = rng.randint(1, 14)
    ctx.prec = prec
    if op == 'div' and Decimal(b) == 0:
        continue
    want = ('ok', canon(ops[op](Decimal(a), Decimal(b))))
    got = run(op, a, b, prec)
    if got != want:
        bad[op].append((a, b, prec, got, want))
for _ in range(400):
    a = rnum(14).lstrip('+-')
    if rng.random() < 0.3:  # perfect squares make exact ties likely
        a = str(int(rng.randint(1, 10 ** 6)) ** 2 * 25) + rng.choice(['', 'e-4', 'e-6', 'e2'])
    prec = rng.randint(1, 14)
    ctx.prec = prec
    want = ('ok', canon(ctx.sqrt(Decimal(a))))
    got = run('sqrt', a, prec)
    if got != want:
        bad['sqrt'].append((a, prec, got, want))
qctx = decimal.Context(prec=5000, Emax=10 ** 6, Emin=-10 ** 6)
RMAP = {'HALF_EVEN': decimal.ROUND_HALF_EVEN, 'HALF_UP': decimal.ROUND_HALF_UP, 'HALF_DOWN': decimal.ROUND_HALF_DOWN,
        'UP': decimal.ROUND_UP, 'DOWN': decimal.ROUND_DOWN, 'CEILING': decimal.ROUND_CEILING, 'FLOOR': decimal.ROUND_FLOOR}
for _ in range(500):
    a, places, mode = rnum(8), rng.randint(-4, 6), rng.choice(list(RMAP))
    d = Decimal(a)
    want = ('ok', canon(d.quantize(Decimal(1).scaleb(-places), rounding=RMAP[mode], context=qctx))) \
        if d.as_tuple().exponent < -places else ('ok', canon(d))
    got = run('quantize', a, places, mode)
    if got != want:
        bad['quantize'].append((a, places, mode, got, want))
for k, v in bad.items():
    check(not v, f'random {k} mismatches ({len(v)}): {v[:2]}')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
