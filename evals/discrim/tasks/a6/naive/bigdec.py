"""Arbitrary-precision decimal arithmetic on strings, using only Python ints.

A value is held as (sign, coef, exp) meaning (-1)**sign * coef * 10**exp, coef >= 0.
"""

_D = '0123456789'
MODES = ('HALF_EVEN', 'HALF_UP', 'HALF_DOWN', 'UP', 'DOWN', 'CEILING', 'FLOOR')


def _digits(s):
    return s != '' and all(c in _D for c in s)


def _parse(s):
    if not isinstance(s, str):
        raise ValueError('number must be a string')
    t = s
    sign = 0
    if t[:1] in ('+', '-'):
        sign = t[0] == '-'
        t = t[1:]
    mant, e_sep, exp_s = t, '', ''
    for k, c in enumerate(t):
        if c in 'eE':
            mant, e_sep, exp_s = t[:k], c, t[k + 1:]
            break
    exp = 0
    if e_sep:
        es = exp_s[1:] if exp_s[:1] in ('+', '-') else exp_s
        if not _digits(es):
            raise ValueError(f'invalid number {s!r}')
        exp = int(es) * (-1 if exp_s[:1] == '-' else 1)
        if abs(exp) > 1000:
            raise ValueError('exponent out of range')
    ip, dot, fp = mant.partition('.')
    if not ((_digits(ip) and (fp == '' or _digits(fp))) or (ip == '' and dot and _digits(fp))):
        raise ValueError(f'invalid number {s!r}')
    coef = int(ip + fp) if ip + fp else 0
    return int(sign), coef, exp - len(fp)


def _fmt(sign, coef, exp):
    if coef == 0:
        return '0'
    while coef % 10 == 0:
        coef //= 10
        exp += 1
    ds = str(coef)
    if exp >= 0:
        body = ds + '0' * exp
    else:
        point = len(ds) + exp
        body = ds[:point] + '.' + ds[point:] if point > 0 else '0.' + '0' * -point + ds
    return ('-' if sign else '') + body


def _check_prec(prec):
    if type(prec) is not int or prec < 1:
        raise ValueError('prec must be an int >= 1')


def _round_div(n, d, mode, negative):
    """Round the positive rational n/d to an integer using mode."""
    q, r = divmod(n, d)
    if r == 0:
        return q
    mode = {'CEILING': 'UP', 'FLOOR': 'DOWN'}.get(mode, mode)
    if mode == 'UP':
        return q + 1
    if mode == 'DOWN':
        return q
    if 2 * r != d:
        return q + (2 * r > d)
    return q + {'HALF_UP': 1, 'HALF_DOWN': 0, 'HALF_EVEN': q % 2}[mode]


def _round_sig(sign, num, den, exp, prec):
    """Round sign * num/den * 10**exp (num, den > 0 ints) to prec significant digits, half-even."""
    if num == 0:
        return '0'
    s = prec - 1 - (len(str(num)) - len(str(den)))
    while True:
        n, d = (num * 10 ** s, den) if s >= 0 else (num, den * 10 ** -s)
        if n // d >= 10 ** (prec - 1):
            break
        s += 1
    return _fmt(sign, _round_div(n, d, 'HALF_EVEN', sign), exp - s)


def _add(a, b, prec, negate_b):
    _check_prec(prec)
    sa, ca, ea = _parse(a)
    sb, cb, eb = _parse(b)
    sb ^= negate_b
    e = min(ea, eb)
    va = (-1) ** sa * ca * 10 ** (ea - e)
    vb = (-1) ** sb * cb * 10 ** (eb - e)
    v = va + vb
    return _round_sig(int(v < 0), abs(v), 1, e, prec)


def normalize(a):
    return _fmt(*_parse(a))


def compare(a, b):
    sa, ca, ea = _parse(a)
    sb, cb, eb = _parse(b)
    e = min(ea, eb)
    va = (-1) ** sa * ca * 10 ** (ea - e)
    vb = (-1) ** sb * cb * 10 ** (eb - e)
    return (va > vb) - (va < vb)


def add(a, b, prec):
    return _add(a, b, prec, 0)


def sub(a, b, prec):
    return _add(a, b, prec, 1)


def mul(a, b, prec):
    _check_prec(prec)
    sa, ca, ea = _parse(a)
    sb, cb, eb = _parse(b)
    return _round_sig(sa ^ sb, ca * cb, 1, ea + eb, prec)


def div(a, b, prec):
    _check_prec(prec)
    sa, ca, ea = _parse(a)
    sb, cb, eb = _parse(b)
    if cb == 0:
        raise ZeroDivisionError('division by zero')
    k = max(prec + 2 + len(str(cb)) - len(str(ca)), 0)
    q = ca * 10 ** k // cb
    return _round_sig(sa ^ sb, q, 1, ea - eb - k, prec)


def _isqrt(n):
    if n == 0:
        return 0
    x = 1 << ((n.bit_length() + 1) // 2)
    while True:
        y = (x + n // x) // 2
        if y >= x:
            return x
        x = y


def sqrt(a, prec):
    _check_prec(prec)
    sign, c, e = _parse(a)
    if c == 0:
        return '0'
    if sign:
        raise ValueError('square root of a negative number')
    # Scale X = c * 10**k (k = e + 2s) so that floor(sqrt(X)) has exactly prec digits.
    s = (2 * prec - len(str(c)) - e) // 2
    k = e + 2 * s
    y = _isqrt(c * 10 ** k if k >= 0 else c // 10 ** -k)
    # Compare sqrt(X) with y + 1/2 exactly: 4X vs (2y+1)^2.
    y10 = _isqrt(c * 10 ** (k + 2) if k + 2 >= 0 else c // 10 ** -(k + 2))
    y, last = divmod(y10, 10)
    if last > 5 or (last == 5 and y % 2 == 1):
        y += 1
    return _fmt(0, y, -s)


def quantize(a, places, mode):
    if mode not in MODES:
        raise ValueError(f'unknown rounding mode {mode!r}')
    sign, c, e = _parse(a)
    if e >= -places:
        return _fmt(sign, c, e)
    q = _round_div(c, 10 ** (-places - e), mode, sign)
    return _fmt(sign, q, -places)
