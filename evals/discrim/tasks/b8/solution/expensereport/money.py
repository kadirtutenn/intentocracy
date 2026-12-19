"""Money helpers. Amounts are decimal.Decimal values in the account currency."""

from decimal import ROUND_HALF_UP, Decimal, InvalidOperation

CENT = Decimal("0.01")


def to_amount(text):
    """Parse an amount as written in the bank export.

    Accepts thousands separators ("1,234.50"), an optional currency sign
    ("$12.00") and accounting negatives in parentheses ("(12.00)").
    """
    s = text.strip().replace(",", "").replace("$", "")
    negative = s.startswith("(") and s.endswith(")")
    if negative:
        s = s[1:-1]
    if "(" in s or ")" in s:
        raise ValueError("not an amount: %r" % text)
    try:
        value = Decimal(s)
    except InvalidOperation:
        raise ValueError("not an amount: %r" % text) from None
    return -value if negative else value


def average(total, count):
    """Average of `count` amounts adding up to `total`, rounded to cents (half up)."""
    if count <= 0:
        raise ValueError("count must be positive")
    return (Decimal(total) / count).quantize(CENT, rounding=ROUND_HALF_UP)


def fmt(amount):
    """Format with two decimals and thousands separators: -1234.5 -> "-1,234.50"."""
    q = amount.quantize(CENT)
    sign = "-" if q < 0 else ""
    return "%s%s" % (sign, "{:,.2f}".format(abs(q)))
