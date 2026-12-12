"""Plain-text reports over a Ledger."""

from .money import format_cents

HEADER = "%-10s %8s %14s %14s" % ("SKU", "ON HAND", "VALUE", "MARGIN")


def stock_report(ledger):
    """One line per SKU (sorted by SKU) followed by a TOTAL line."""
    lines = [HEADER]
    for sku in ledger.skus():
        lines.append(
            "%-10s %8d %14s %14s"
            % (
                sku,
                ledger.on_hand(sku),
                format_cents(ledger.valuation(sku)),
                format_cents(ledger.margin(sku)),
            )
        )
    total_margin = sum(ledger.margin(sku) for sku in ledger.skus())
    lines.append(
        "%-10s %8s %14s %14s"
        % ("TOTAL", "", format_cents(ledger.valuation()), format_cents(total_margin))
    )
    return "\n".join(lines)
