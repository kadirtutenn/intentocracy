"""Load ledger operations from simple comma separated text."""


def load_lines(ledger, text):
    """Apply lines of the form `receive,SKU,QTY,PRICE` or `sell,SKU,QTY,PRICE`.

    Blank lines and lines starting with '#' are skipped. Returns the number
    of operations applied.
    """
    applied = 0
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = [p.strip() for p in line.split(",")]
        if len(parts) != 4:
            raise ValueError("line %d: expected 4 fields, got %d" % (lineno, len(parts)))
        kind, sku, qty, price = parts
        if kind == "receive":
            ledger.receive(sku, int(qty), price)
        elif kind == "sell":
            ledger.sell(sku, int(qty), price)
        else:
            raise ValueError("line %d: unknown operation %r" % (lineno, kind))
        applied += 1
    return applied
