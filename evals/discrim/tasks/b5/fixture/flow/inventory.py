"""Warehouse stock with reservations."""


class InsufficientStock(Exception):
    pass


class Inventory:
    def __init__(self, stock):
        self._stock = dict(stock)
        self._reserved = {}

    def available(self, sku):
        """Units on the shelf that are not reserved yet."""
        return self._stock.get(sku, 0) - self._reserved.get(sku, 0)

    def reserved(self, sku):
        return self._reserved.get(sku, 0)

    def reserve(self, sku, qty):
        if qty <= 0:
            raise ValueError("qty must be positive")
        if qty > self.available(sku):
            raise InsufficientStock(
                "%s: need %d, only %d available" % (sku, qty, self.available(sku))
            )
        self._reserved[sku] = self._reserved.get(sku, 0) + qty

    def release(self, sku, qty):
        if qty <= 0 or qty > self.reserved(sku):
            raise ValueError("cannot release %d of %s" % (qty, sku))
        self._reserved[sku] -= qty
        if not self._reserved[sku]:
            del self._reserved[sku]

    def restock(self, sku, qty):
        if qty <= 0:
            raise ValueError("qty must be positive")
        self._stock[sku] = self._stock.get(sku, 0) + qty
