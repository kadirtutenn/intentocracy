"""FIFO cost lots for a single SKU."""


class InsufficientStock(Exception):
    """Raised when a sale asks for more units than are on hand."""


class Lot:
    __slots__ = ("qty", "unit_cents", "seq")

    def __init__(self, qty, unit_cents, seq):
        self.qty = qty
        self.unit_cents = unit_cents
        self.seq = seq

    def value(self):
        return self.qty * self.unit_cents

    def __repr__(self):
        return "Lot(qty=%d, unit_cents=%d, seq=%d)" % (self.qty, self.unit_cents, self.seq)


class LotQueue:
    """The open lots of one SKU, oldest first."""

    def __init__(self, lots=None):
        self.lots = list(lots) if lots is not None else []

    def push(self, lot):
        self.lots.append(lot)

    def total_qty(self):
        return sum(lot.qty for lot in self.lots)

    def value(self):
        return sum(lot.value() for lot in self.lots)

    def take(self, qty):
        """Remove `qty` units, oldest lots first.

        Returns a list of (units, unit_cents) pairs describing what was consumed.
        """
        if qty > self.total_qty():
            raise InsufficientStock("asked for %d, only %d on hand" % (qty, self.total_qty()))
        taken = []
        while qty:
            head = self.lots[0]
            n = min(qty, head.qty)
            head.qty -= n
            qty -= n
            taken.append((n, head.unit_cents))
            if head.qty == 0:
                self.lots.pop(0)
        return taken

    def __len__(self):
        return len(self.lots)
