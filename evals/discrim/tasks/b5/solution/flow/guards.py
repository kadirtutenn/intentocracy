"""Business rules checked before a transition is allowed."""

class GuardError(Exception):
    """A transition is structurally valid but not allowed right now."""


def four_eyes(order, actor):
    """An order may not be approved by the person who submitted it."""
    submitter = next((who for _src, _dst, event, who in reversed(order.history()) if event == "submit"), None)
    if submitter == actor:
        raise GuardError("%s submitted order %s and cannot approve it" % (actor, order.order_id))


def in_stock(order, actor):
    """Every line of the order must be available in the warehouse."""
    for sku, qty in order.items.items():
        available = order.inventory.available(sku)
        if qty > available:
            raise GuardError("order %s cannot ship: %s: need %d, only %d available"
                             % (order.order_id, sku, qty, available))


GUARDS = {
    "approve": four_eyes,
    "ship": in_stock,
}
