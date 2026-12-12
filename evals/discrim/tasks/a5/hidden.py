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

PATH = 'ignore.py'
if not os.path.exists(PATH):
    print('FAIL: ignore.py missing')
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
    import ignore as M
except Exception as e:  # noqa: BLE001
    print(f'FAIL: import error {e!r}')
    sys.exit(1)

T, F = True, False
SUITES = [
    ('*.log\n!important.log\nbuild/\n/root.txt\ndoc/*.txt\n', [
        ('a.log', F, T), ('x/y/a.log', F, T), ('important.log', F, F), ('x/important.log', F, F),
        ('build', T, T), ('build', F, F), ('build/x.c', F, T), ('src/build/x.c', F, T), ('root.txt', F, T),
        ('sub/root.txt', F, F), ('doc/a.txt', F, T), ('doc/x/a.txt', F, F), ('a/doc/a.txt', F, F),
        ('a.logx', F, F)]),
    ('logs/\n!logs/keep.txt\n/foo/*\n!/foo/bar\n', [
        ('logs/keep.txt', F, T), ('logs', T, T), ('foo/bar', T, F), ('foo/bar/x', F, F), ('foo/baz', F, T),
        ('foo/baz/x', F, T), ('foo', T, F), ('a/foo/baz', F, F)]),
    ('**/cache\nsrc/**/gen\nout/**\na**b\n**.tmp\n', [
        ('cache', F, T), ('x/y/cache', F, T), ('src/gen', F, T), ('src/a/b/gen', F, T), ('x/src/gen', F, F),
        ('srcgen', F, F), ('out', T, F), ('out/a', F, T), ('out/a/b', F, T), ('axxb', F, T), ('ab', F, T),
        ('a/b', F, F), ('x/y.tmp', F, T)]),
    ('\\#notcomment\n# comment\n\\!bang\nspace\\ \ntrail   \n  lead\n', [
        ('#notcomment', F, T), ('# comment', F, F), ('!bang', F, T), ('space ', F, T), ('space', F, F),
        ('trail', F, T), ('trail   ', F, F), ('  lead', F, T), ('lead', F, F)]),
    ('[abc].txt\n[!x-z]?.md\n[]a].c\nfile[0-9].py\nx[/]y\nunclosed[\n[^a]b\n[a\\]]q\n[-z]w\n\\*star\n', [
        ('a.txt', F, T), ('d.txt', F, F), ('b1.md', F, T), ('y1.md', F, F), ('a.c', F, T), (']. c', F, F),
        ('].c', F, T), ('b.c', F, F), ('file7.py', F, T), ('filex.py', F, F), ('x/y', F, F), ('unclosed[', F, T),
        ('cb', F, T), ('ab', F, F), (']q', F, T), ('-w', F, T), ('zw', F, T), ('yw', F, F), ('*star', F, T),
        ('xstar', F, F)]),
    ('*.txt\n!*.txt\n*.txt\n', [('a.txt', F, T)]),
    ('!a.txt\n*.txt\n', [('a.txt', F, T)]),
    ('*\n!*/\n!*.py\n', [
        ('a.py', F, F), ('a.txt', F, T), ('src', T, F), ('src/a.py', F, F), ('src/a.txt', F, T), ('src/sub/b.py', F, F)]),
    ('a/b\n/c\nd/\n', [('a/b', F, T), ('x/a/b', F, F), ('c', F, T), ('x/c', F, F), ('x/d', T, T), ('x/d/f', F, T),
                       ('x/d', F, F)]),
    ('**\n', [('anything', F, T), ('a/b/c', F, T)]),
    ('abc/**\n', [('abc', T, F), ('abc/d', F, T), ('abc/d/e', T, T)]),
    ('*.bin\r\n!y.bin\r\n', [('x.bin', F, T), ('y.bin', F, F)]),
    ('foo\\\n', [('foo', F, F), ('foo\\', F, F)]),
    ('d/a?b\nq?r\n', [('d/a/b', F, F), ('d/axb', F, T), ('q/r', F, F), ('z/qxr', F, T)]),
    ('d/*\n', [('d/x', F, T), ('d/x/y', F, T), ('d', T, F)]),
    ('/\n!\n#x\n   \nkeep\n', [('keep', F, T), ('x', F, F)]),
    ('a/**/b/**\n', [('a/b/c', F, T), ('a/x/y/b/c', F, T), ('a/b', T, F)]),
]
for text, cases in SUITES:
    try:
        rules = M.IgnoreRules(text)
    except Exception as e:  # noqa: BLE001
        check(False, f'IgnoreRules({text!r}) raised {e!r}')
        continue
    for path, is_dir, want in cases:
        try:
            got = rules.ignored(path, is_dir)
        except Exception as e:  # noqa: BLE001
            got = repr(e)
        check(got is want, f'rules {text!r}: ignored({path!r}, is_dir={is_dir}) -> {got}, want {want}')

r = M.IgnoreRules('x\n')
check(r.ignored('x') is True and r.ignored('a/x') is True, 'is_dir defaults to False')

if FAILS:
    print(f'FAIL {len(FAILS)}/{N[0]} assertions failed:')
    for f in FAILS[:20]:
        print('  -', f)
    sys.exit(1)
print(f'OK {N[0]} assertions')
