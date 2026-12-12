from bigdec import add, div, normalize, quantize

assert normalize('+007.10') == '7.1', 'normalize'
assert add('0.1', '0.2', 5) == '0.3', 'add'
assert div('1', '3', 5) == '0.33333', 'div'
assert quantize('2.5', 0, 'HALF_UP') == '3', 'quantize'
print('smoke ok')
