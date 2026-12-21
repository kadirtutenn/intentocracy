"""The stock ledger: receipts, sales, FIFO cost of goods sold."""

from .lots import Lot, LotQueue
from .money import parse_price


def _check_qty(qty):
    if not isinstance(qty, int) or isinstance(qty, bool) or qty <= 0:
        raise ValueError("quantity must be a positive int, got %r" % (qty,))


class Ledger:
    def __init__(self):
        self._queues = {}
        self._events = []
        self._revenue = {}
        self._cogs = {}
        self._seq = 0

    def _queue(self, sku):
        queue = self._queues.get(sku)
        if queue is None:
            queue = LotQueue()
            self._queues[sku] = queue
        return queue

    def _next_seq(self):
        self._seq += 1
        return self._seq

    def receive(self, sku, qty, price):
        """Add `qty` units of `sku` bought at unit `price` (a string like "4.35")."""
        _check_qty(qty)
        unit = parse_price(price)
        lot = Lot(qty, unit, self._next_seq())
        self._queue(sku).push(lot)
        self._events.append(("receive", sku, lot))

    def sell(self, sku, qty, price):
        """Sell `qty` units at unit `price`. Returns the FIFO cost of goods sold in cents."""
        _check_qty(qty)
        unit = parse_price(price)
        taken = self._queue(sku).take(qty)
        cost = sum(n * c for n, c in taken)
        self._revenue[sku] = self._revenue.get(sku, 0) + qty * unit
        self._cogs[sku] = self._cogs.get(sku, 0) + cost
        self._events.append(("sell", sku, Lot(qty, unit, self._next_seq())))
        return cost

    def on_hand(self, sku):
        queue = self._queues.get(sku)
        return queue.total_qty() if queue else 0

    def valuation(self, sku=None):
        """Cost value of the stock on hand, for one SKU or for all SKUs."""
        if sku is not None:
            queue = self._queues.get(sku)
            return queue.value() if queue else 0
        return sum(queue.value() for queue in self._queues.values())

    def margin(self, sku):
        """Revenue minus cost of goods sold for `sku`, in cents."""
        return self._revenue.get(sku, 0) - self._cogs.get(sku, 0)

    def skus(self):
        return sorted(self._queues)

    def events(self):
        """History as (kind, sku, qty, unit_cents) tuples, oldest first."""
        return [(kind, sku, lot.qty, lot.unit_cents) for kind, sku, lot in self._events]
