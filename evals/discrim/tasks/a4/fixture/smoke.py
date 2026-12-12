from jsonparse import JSONError, parse

assert parse('{"a": [1, 2.5, "x", true, null]}') == {'a': [1, 2.5, 'x', True, None]}, 'basic document'
assert parse('"\\n\\u00e9"') == '\né', 'escapes'
try:
    parse('[1,]')
except JSONError as e:
    assert (e.pos, e.line, e.col) == (3, 1, 4), f'trailing comma position {(e.pos, e.line, e.col)}'
else:
    raise SystemExit('[1,] did not raise JSONError')
print('smoke ok')
