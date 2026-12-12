"""Carts and lines. Lines keep their position; rules refer to lines by index."""
from dataclasses import dataclass, field


@dataclass(frozen=True)
class Line:
    sku: str
    unit_cents: int
    qty: int
    tags: frozenset = field(default_factory=frozenset)

    def __post_init__(self):
        if not self.sku:
            raise ValueError("sku required")
        if not isinstance(self.unit_cents, int) or self.unit_cents < 0:
            raise ValueError("unit_cents must be an int >= 0")
        if not isinstance(self.qty, int) or self.qty < 1:
            raise ValueError("qty must be an int >= 1")
        object.__setattr__(self, "tags", frozenset(self.tags))

    @property
    def gross(self):
        return self.unit_cents * self.qty


class Cart:
    def __init__(self, lines=()):
        self.lines = tuple(lines)

    def __len__(self):
        return len(self.lines)

    @property
    def subtotal(self):
        return sum(line.gross for line in self.lines)
