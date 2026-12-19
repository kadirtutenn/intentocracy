import sys
from fractions import Fraction

from exprcalc import ExprError, evaluate

assert evaluate('1+2*3') == Fraction(7), 'precedence'
assert evaluate('2^3^2') == Fraction(512), 'power is right-associative'
assert evaluate('0.1+0.2') == Fraction(3, 10), 'exact decimals'
try:
    evaluate('1/0')
except ExprError as e:
    assert e.pos == 1, f'division by zero pos {e.pos}'
else:
    sys.exit('1/0 did not raise ExprError')
print('smoke ok')
