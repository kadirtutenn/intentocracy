import ast, os, signal, sys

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

PATH = 'patcher.py'
if not os.path.exists(PATH):
    print('FAIL: patcher.py missing')
    sys.exit(1)
for node in ast.walk(ast.parse(open(PATH, encoding='utf-8').read())):
    mods = [a.name for a in node.names] if isinstance(node, ast.Import) else \
        [node.module or '.'] if isinstance(node, ast.ImportFrom) else []
    for m in mods:
        if m != 're':
            print(f'FAIL: forbidden import {m}')
            sys.exit(1)
    if isinstance(node, ast.Name) and node.id in ('eval', 'exec', '__import__'):
        print(f'FAIL: forbidden builtin {node.id}')
        sys.exit(1)

try:
    import patcher as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)


def L(*lines):
    return ''.join(x + '\n' for x in lines)


def run(orig, patch):
    try:
        return ('ok', M.apply_patch(orig, patch))
    except M.PatchError as e:
        return ('PatchError', getattr(e, 'hunk', None))
    except Exception as e:  # noqa: BLE001
        return ('exc', type(e).__name__, str(e)[:80])


BASE = [f'l{k}' for k in range(1, 21)]
B20 = L(*BASE)


def with_(i, new, lines=BASE):
    out = list(lines)
    out[i] = new
    return L(*out)


HDR = '--- a/f.txt\n+++ b/f.txt\n'
CASES = [
    ('exact', B20, HDR + '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n l4\n', with_(2, 'L3')),
    ('section heading', B20, '@@ -2,3 +2,3 @@ def foo():\n l2\n-l3\n+L3\n l4\n', with_(2, 'L3')),
    ('offset +3', L('x1', 'x2', 'x3', *BASE), '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n l4\n', L('x1', 'x2', 'x3', *with_(2, 'L3').splitlines())),
    ('offset -1', L(*BASE[1:]), '@@ -5,3 +5,3 @@\n l5\n-l6\n+L6\n l7\n', L(*with_(5, 'L6').splitlines()[1:])),
    ('+1 tried before -1', L('p', 'X', 'c', 'X', 'c', 'r'), '@@ -3,2 +3,2 @@\n-X\n+Y\n c\n', L('p', 'X', 'c', 'Y', 'c', 'r')),
    ('fuzz 1 leading', B20, '@@ -3,4 +3,4 @@\n zz\n l4\n-l5\n+L5\n l6\n', with_(4, 'L5')),
    ('fuzz 1 trailing', B20, '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n zz\n', with_(2, 'L3')),
    ('fuzz 2', B20, '@@ -2,4 +2,4 @@\n q1\n q2\n l4\n-l5\n+L5\n', with_(4, 'L5')),
    ('exact far beats fuzz near', L('q', 'A', 'B', 'C', 'x', 'x', 'x', 'x', 'P', 'A', 'B', 'C'),
     '@@ -1,4 +1,4 @@\n P\n A\n-B\n+b\n C\n', L('q', 'A', 'B', 'C', 'x', 'x', 'x', 'x', 'P', 'A', 'b', 'C')),
    ('no newline, removed line marked', 'a\nb', '@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n', 'a\nc\n'),
    ('no newline, both marked', 'a\nb', '@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n', 'a\nc'),
    ('append without newline', 'a\nb\n', '@@ -2,0 +3,1 @@\n+c\n\\ No newline at end of file\n', 'a\nb\nc'),
    ('untouched last line keeps missing newline', 'a\nb', '@@ -1 +1 @@\n-a\n+A\n', 'A\nb'),
    ('context line marked', 'a\nb', '@@ -1,2 +1,3 @@\n-a\n+A\n+A2\n b\n\\ No newline at end of file\n', 'A\nA2\nb'),
    ('insert at start', 'a\n', '@@ -0,0 +1,2 @@\n+x\n+y\n', 'x\ny\na\n'),
    ('insert after line 1, omitted count', 'a\nb\n', '@@ -1,0 +2 @@\n+m\n', 'a\nm\nb\n'),
    ('empty line is context', 'a\n\nb\n', '@@ -1,3 +1,3 @@\n a\n\n-b\n+B\n', 'a\n\nB\n'),
    ('no hunks', 'a\nb\n', '--- a\n+++ b\n', 'a\nb\n'),
    ('empty original', '', '@@ -0,0 +1 @@\n+only\n', 'only\n'),
    ('delete everything', 'a\nb\n', '@@ -1,2 +0,0 @@\n-a\n-b\n', ''),
    ('two hunks, original coordinates', B20, '@@ -2,2 +2,4 @@\n l2\n+n1\n+n2\n l3\n@@ -10,3 +12,3 @@\n l10\n-l11\n+L11\n l12\n',
     L('l1', 'l2', 'n1', 'n2', *BASE[2:10], 'L11', *BASE[11:])),
    ('garbage between hunks ignored', B20, '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n l4\nsome junk\n@@ -8 +8 @@\n-l8\n+L8\n',
     L(*with_(7, 'L8', with_(2, 'L3').splitlines()).splitlines())),
    ('context-only hunk skipped', B20, '@@ -1,2 +1,2 @@\n nope\n nope2\n@@ -4 +4 @@\n-l4\n+L4\n', with_(3, 'L4')),
    ('drift carries to next hunk', L('e1', 'e2', 'e3', 'e4', 'e5', 'a', 'b', 'c', 'k', 'X', 'k', 'n1', 'n2', 'k', 'X', 'k', 't'),
     '@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -9,3 +9,3 @@\n k\n-X\n+Y\n k\n',
     L('e1', 'e2', 'e3', 'e4', 'e5', 'a', 'B', 'c', 'k', 'X', 'k', 'n1', 'n2', 'k', 'Y', 'k', 't')),
    ('floor forbids matching before previous hunk', L('a', 'b', 'x', 'y', 'z', 'a', 'b'),
     '@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -3,2 +3,2 @@\n a\n-b\n+B\n', L('A', 'b', 'x', 'y', 'z', 'a', 'B')),
    ('CR is content', 'a\r\nb\r\n', '@@ -2 +2 @@\n-b\r\n+c\r\n', 'a\r\nc\r\n'),
    ('fuzz keeps original context lines', L('h', 'one', 'two', 'three'), '@@ -1,3 +1,3 @@\n H\n-one\n+ONE\n two\n', L('h', 'ONE', 'two', 'three')),
]
for name, orig, patch, want in CASES:
    got = run(orig, patch)
    check(got == ('ok', want), f'{name}: got {got!r}, want {want!r}')

ERRORS = [
    ('mismatch', B20, '@@ -3 +3 @@\n-nothere\n+x\n', 1),
    ('fuzz 3 not allowed', B20, '@@ -2,7 +2,7 @@\n q1\n q2\n q3\n l5\n-l6\n+L6\n l7\n', 1),
    ('second hunk fails', B20, '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n l4\n@@ -9 +9 @@\n-zzz\n+L9\n', 2),
    ('bad body line', B20, '@@ -2,3 +2,3 @@\n l2\n?l3\n+L3\n l4\n', 1),
    ('truncated', B20, '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n', 1),
    ('header inside body', B20, '@@ -2,3 +2,3 @@\n l2\n-l3\n@@ -5 +5 @@\n', 1),
    ('count exceeded', B20, '@@ -2,1 +2,2 @@\n-l2\n-l3\n+x\n', 1),
    ('bad header', B20, '@@ -2,3 +2,3 @@\n l2\n-l3\n+L3\n l4\n@@ -x +1 @@\n-l9\n+L9\n', 2),
    ('overlap with previous hunk', L('a', 'b', 'c'), '@@ -1,2 +1,2 @@\n a\n-b\n+B\n@@ -2 +2 @@\n-b\n+Q\n', 2),
    ('whitespace matters', 'a \nb\n', '@@ -1 +1 @@\n-a\n+A\n', 1),
]
for name, orig, patch, want in ERRORS:
    got = run(orig, patch)
    check(got == ('PatchError', want), f'{name}: got {got!r}, want PatchError hunk {want}')

check(issubclass(M.PatchError, Exception), 'PatchError is an Exception')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
