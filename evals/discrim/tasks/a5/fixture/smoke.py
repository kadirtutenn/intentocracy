from ignore import IgnoreRules

r = IgnoreRules('# comment\n*.log\n!important.log\n/dist\n')
assert r.ignored('a/b/debug.log') is True, '*.log at any depth'
assert r.ignored('important.log') is False, 'negation'
assert r.ignored('dist', is_dir=True) is True and r.ignored('src/dist') is False, 'anchored pattern'
print('smoke ok')
