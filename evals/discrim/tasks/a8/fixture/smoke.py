from minire import RegexError, search

assert search('b+', 'abbbc') == (1, 4, ()), 'greedy plus'
assert search('(a|b)(c)', 'xbc') == (1, 3, ((1, 2), (2, 3))), 'groups'
assert search('^z', 'az') is None, 'anchor'
try:
    search('a**', '')
except RegexError:
    pass
else:
    raise SystemExit('a** did not raise RegexError')
print('smoke ok')
