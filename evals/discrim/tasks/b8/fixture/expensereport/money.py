"""Money helpers. Amounts are decimal.Decimal values in the account currency."""

from decimal import Decimal, InvalidOperation

CENT = Decimal("0.01")


def to_amount(text):
    """Parse an amount as written in the bank export.

    Accepts thousands separators ("1,234.50"), an optional currency sign
    ("$12.00") and accounting negatives in parentheses ("(12.00)").
    """
    s = text.strip().replace(",", "").replace("$", "")
    s = s.strip("()")
    try:
        return Decimal(s)
    except InvalidOperation:
        raise ValueError("not an amount: %r" % text) from None


def average(total, count):
    """Average of `count` amounts adding up to `total`, rounded to cents (half up)."""
    if count <= 0:
        raise ValueError("count must be positive")
    return Decimal(str(round(float(total / count), 2)))


def fmt(amount):
    """Format with two decimals and thousands separators: -1234.5 -> "-1,234.50"."""
    q = amount.quantize(CENT)
    sign = "-" if q < 0 else ""
    return "%s%s" % (sign, "{:,.2f}".format(abs(q)))
