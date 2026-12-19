"""Money helpers. Every amount inside stockbook is an integer number of cents."""


class PriceError(ValueError):
    """Raised for a price string that cannot be accepted."""


def parse_price(text):
    """Parse a non-negative decimal price such as "4.35" or "12" into cents.

    At most two decimals are accepted. Surrounding whitespace is ignored.
    """
    if not isinstance(text, str):
        raise PriceError("price must be a string, got %r" % (text,))
    s = text.strip()
    if not s:
        raise PriceError("empty price")
    if s[0] in "+-":
        raise PriceError("signed prices are not accepted: %r" % text)
    whole, dot, frac = s.partition(".")
    if not whole.isdigit() or (dot and not frac.isdigit()):
        raise PriceError("not a price: %r" % text)
    if len(frac) > 2:
        raise PriceError("more than two decimals: %r" % text)
    return int(whole) * 100 + int(frac.ljust(2, "0") or "0")


def format_cents(cents):
    """Render integer cents with thousands separators, e.g. 123456 -> "1,234.56"."""
    sign = "-" if cents < 0 else ""
    whole, rest = divmod(abs(cents), 100)
    return "{}{:,}.{:02d}".format(sign, whole, rest)


def split_evenly(cents, parts):
    """Split an amount into `parts` integer shares that add up exactly."""
    if parts <= 0:
        raise ValueError("parts must be positive")
    base, extra = divmod(cents, parts)
    return [base + (1 if i < extra else 0) for i in range(parts)]
