"""Next fire time for 5-field cron expressions."""
import datetime as _dt

MACROS = {
    '@yearly': '0 0 1 1 *', '@annually': '0 0 1 1 *', '@monthly': '0 0 1 * *',
    '@weekly': '0 0 * * 0', '@daily': '0 0 * * *', '@midnight': '0 0 * * *', '@hourly': '0 * * * *',
}
MONTHS = {n: i + 1 for i, n in enumerate(
    ['jan', 'feb', 'mar', 'apr', 'may', 'jun', 'jul', 'aug', 'sep', 'oct', 'nov', 'dec'])}
DOWS = {n: i for i, n in enumerate(['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'])}
FIELDS = [(0, 59, None), (0, 23, None), (1, 31, None), (1, 12, MONTHS), (0, 7, DOWS)]
_ONE_MIN = _dt.timedelta(minutes=1)


def _num(tok):
    if not tok or any(c not in '0123456789' for c in tok):
        raise ValueError(f'bad number {tok!r}')
    return int(tok)


def _value(tok, lo, hi, names):
    if names and tok.upper() in [n.upper() for n in names]:
        return names[tok.lower()]
    if names and tok.isalpha():
        raise ValueError('unknown name')
    v = _num(tok)
    if not lo <= v <= hi:
        raise ValueError(f'value {v} out of range')
    return v


def _field(text, idx):
    lo, hi, names = FIELDS[idx]
    out = set()
    for item in text.split(','):
        rng, slash, step = item.partition('/')
        s = _num(step) if slash else 1
        if s < 1:
            raise ValueError('step must be >= 1')
        if rng == '*':
            a, b = lo, hi
        elif '-' in rng:
            x, _, y = rng.partition('-')
            a, b = _value(x, lo, hi, names), _value(y, lo, hi, names)
            if a > b:
                raise ValueError(f'reversed range {rng!r}')
        else:
            a = b = _value(rng, lo, hi, names)
        out.update(range(a, b + 1, s))
    if idx == 4 and 7 in out:
        out.discard(7)
        out.add(0)
    return out


def _parse(expr):
    expr = expr.strip()
    if expr.startswith('@'):
        if expr not in MACROS:
            raise ValueError(f'unknown macro {expr!r}')
        expr = MACROS[expr]
    parts = expr.replace('\t', ' ').split(' ')
    parts = [p for p in parts if p]
    if len(parts) != 5:
        raise ValueError('expected 5 fields')
    sets = [_field(p, i) for i, p in enumerate(parts)]
    restricted = (not parts[2].startswith('*'), not parts[4].startswith('*'))
    return sets, restricted


def next_fire(expr, after):
    (mins, hours, doms, months, dows), (dom_r, dow_r) = _parse(expr)

    def day_ok(t):
        a, b = t.day in doms, t.isoweekday() % 7 in dows
        return a and b

    limit = after.year + 9
    try:
        t = after.replace(second=0, microsecond=0) + _ONE_MIN
        while t.year < limit:
            if t.month not in months:
                y, m = (t.year + 1, 1) if t.month == 12 else (t.year, t.month + 1)
                t = _dt.datetime(y, m, 1)
            elif not day_ok(t):
                t = _dt.datetime(t.year, t.month, t.day) + _dt.timedelta(days=1)
            elif t.hour not in hours:
                t = t.replace(minute=0) + _dt.timedelta(hours=1)
            elif t.minute not in mins:
                t += _ONE_MIN
            else:
                return t
    except (OverflowError, ValueError):  # ran past 9999-12-31
        return None
    return None
