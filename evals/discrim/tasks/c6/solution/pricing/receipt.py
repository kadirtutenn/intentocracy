"""Priced results."""
from dataclasses import dataclass

from .money import fmt


@dataclass(frozen=True)
class Adjustment:
    rule_id: str
    cents: int


class LineResult:
    def __init__(self, line, adjustments):
        self.line = line
        self.adjustments = list(adjustments)

    @property
    def discount(self):
        return sum(a.cents for a in self.adjustments)

    @property
    def total(self):
        return self.line.gross - self.discount


class Receipt:
    def __init__(self, lines, codes_used=()):
        self.lines = list(lines)
        self.codes_used = list(codes_used)

    @property
    def subtotal(self):
        return sum(r.line.gross for r in self.lines)

    @property
    def discount(self):
        return sum(r.discount for r in self.lines)

    @property
    def total(self):
        return self.subtotal - self.discount

    def to_dict(self):
        return {
            "lines": [{"sku": r.line.sku, "qty": r.line.qty, "gross": r.line.gross,
                       "adjustments": [[a.rule_id, a.cents] for a in r.adjustments],
                       "total": r.total} for r in self.lines],
            "subtotal": self.subtotal, "discount": self.discount, "total": self.total,
        }

    def render(self):
        out = []
        for r in self.lines:
            out.append(f"{r.line.sku} x{r.line.qty}  {fmt(r.line.gross)}")
            for a in r.adjustments:
                out.append(f"    {a.rule_id}  -{fmt(a.cents)}")
        out.append(f"subtotal  {fmt(self.subtotal)}")
        out.append(f"discount  -{fmt(self.discount)}")
        out.append(f"total     {fmt(self.total)}")
        return "\n".join(out)
