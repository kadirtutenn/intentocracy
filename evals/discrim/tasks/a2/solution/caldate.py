"""Proleptic Gregorian date arithmetic on YYYY-MM-DD strings, no imports."""

_MDAYS = (31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31)
_DIGITS = '0123456789'
_MIN_ORD, _MAX_ORD = 1, 3652059  # 0001-01-01 .. 9999-12-31


def _leap(y):
    return y % 4 == 0 and (y % 100 != 0 or y % 400 == 0)


def _mlen(y, m):
    return 29 if m == 2 and _leap(y) else _MDAYS[m - 1]


def parse(s):
    if not isinstance(s, str) or len(s) != 10 or s[4] != '-' or s[7] != '-':
        raise ValueError(f'invalid date {s!r}')
    for i in (0, 1, 2, 3, 5, 6, 8, 9):
        if s[i] not in _DIGITS:
            raise ValueError(f'invalid date {s!r}')
    y, m, d = int(s[:4]), int(s[5:7]), int(s[8:])
    if not (1 <= y <= 9999 and 1 <= m <= 12 and 1 <= d <= _mlen(y, m)):
        raise ValueError(f'invalid date {s!r}')
    return y, m, d


def _fmt(y, m, d):
    return f'{y:04d}-{m:02d}-{d:02d}'


def _ord(y, m, d):
    y1 = y - 1
    n = 365 * y1 + y1 // 4 - y1 // 100 + y1 // 400
    for mm in range(1, m):
        n += _mlen(y, mm)
    return n + d


def _from_ord(n):
    if not _MIN_ORD <= n <= _MAX_ORD:
        raise ValueError('date out of range')
    n -= 1
    n400, n = divmod(n, 146097)
    n100, n = divmod(n, 36524)
    n4, n = divmod(n, 1461)
    n1, n = divmod(n, 365)
    y = n400 * 400 + n100 * 100 + n4 * 4 + n1 + 1
    if n1 == 4 or n100 == 4:
        return _fmt(y - 1, 12, 31)
    m = 1
    while n >= _mlen(y, m):
        n -= _mlen(y, m)
        m += 1
    return _fmt(y, m, n + 1)


def _o(s):
    return _ord(*parse(s))


def weekday(s):
    return (_o(s) - 1) % 7


def add_days(s, n):
    return _from_ord(_o(s) + n)


def days_between(a, b):
    return _o(b) - _o(a)


def add_months(s, n):
    y, m, d = parse(s)
    total = y * 12 + (m - 1) + n
    y, m = divmod(total, 12)
    m += 1
    if not 1 <= y <= 9999:
        raise ValueError('date out of range')
    return _fmt(y, m, min(d, _mlen(y, m)))


def iso_week(s):
    o = _o(s)
    wd = (o - 1) % 7
    thursday = o + 3 - wd  # always in range: 0001-01-01 is a Monday, 9999-12-31 a Friday
    iso_year = int(_from_ord(thursday)[:4])
    return iso_year, (thursday - _ord(iso_year, 1, 1)) // 7 + 1, wd + 1


def nth_weekday(year, month, wd, n):
    if not (1 <= year <= 9999 and 1 <= month <= 12 and 0 <= wd <= 6 and n != 0 and abs(n) <= 5):
        raise ValueError('invalid arguments')
    last = _mlen(year, month)
    if n > 0:
        first_wd = (_ord(year, month, 1) - 1) % 7
        day = 1 + (wd - first_wd) % 7 + 7 * (n - 1)
    else:
        last_wd = (_ord(year, month, last) - 1) % 7
        day = last - (last_wd - wd) % 7 - 7 * (-n - 1)
    if not 1 <= day <= last:
        return None
    return _fmt(year, month, day)


def _weekdays_before(o):
    """Number of Mon-Fri ordinals in [1, o)."""
    q, r = divmod(o - 1, 7)
    return 5 * q + min(r, 5)


def business_days(a, b, holidays=()):
    oa, ob = _o(a), _o(b)
    hol = {_o(h) for h in holidays}
    if ob < oa:
        return -business_days(b, a, holidays)
    count = _weekdays_before(ob) - _weekdays_before(oa)
    return count - sum(1 for h in hol if oa <= h < ob and (h - 1) % 7 < 5)
