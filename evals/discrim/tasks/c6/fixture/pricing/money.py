"""Money helpers.

All amounts are integer cents. Percentages are applied per line with
banker's rounding (ROUND_HALF_EVEN) to the cent -- pct_of(1005, "10") == 100
because 100.5 rounds to 100. Never round an order total, only line amounts.
"""
from decimal import Decimal, ROUND_HALF_EVEN, InvalidOperation


def to_cents(text):
    """'12.34' -> 1234. Raises ValueError for sub-cent or malformed amounts."""
    try:
        value = Decimal(str(text)) * 100
    except InvalidOperation:
        raise ValueError(f"bad amount {text!r}") from None
    if value != value.to_integral_value():
        raise ValueError(f"amount {text!r} has sub-cent precision")
    return int(value)


def percent(value):
    """Parse a percentage (int or decimal string) in (0, 100]."""
    if isinstance(value, bool) or isinstance(value, float):
        raise ValueError("percent must be an int or a decimal string")
    try:
        p = Decimal(str(value))
    except InvalidOperation:
        raise ValueError(f"bad percent {value!r}") from None
    if not 0 < p <= 100:
        raise ValueError(f"percent {value!r} outside (0, 100]")
    return p


def pct_of(cents, pct):
    exact = Decimal(cents) * Decimal(pct) / 100
    return int(exact.quantize(Decimal(1), rounding=ROUND_HALF_EVEN))


def fmt(cents):
    sign = "-" if cents < 0 else ""
    cents = abs(cents)
    return f"{sign}{cents // 100}.{cents % 100:02d}"
