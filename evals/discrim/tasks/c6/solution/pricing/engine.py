"""Pricing engine.

Rules are considered in (priority, position in the rule list) order. For
each line:

  * the discounts of all stackable rules are added up;
  * non-stackable rules never combine with anything: the line gets either the
    stackable sum or the single largest non-stackable discount, whichever is
    larger (a tie goes to the stackable sum; between equal non-stackable
    discounts the earlier rule in that order wins);
  * a line's discount never exceeds its gross amount. When the cap applies,
    adjustments are reduced starting from the last one in rule order, and
    adjustments reduced to zero are dropped.

Adjustments are recorded per line in rule order.

Coupon codes: a rule with a code takes part only when price() is given that
code (case-insensitive); otherwise it is treated as absent from the list.
"""
from .receipt import Adjustment, LineResult, Receipt


def price(cart, rules, codes=()):
    wanted = {c.casefold() for c in codes}
    rules = [r for r in rules if getattr(r, "code", None) is None or r.code.casefold() in wanted]
    order = sorted(range(len(rules)), key=lambda i: (rules[i].priority, i))
    found = {i: rules[i].line_discounts(cart) for i in order}
    results = []
    for li, line in enumerate(cart.lines):
        stack, best = [], None
        for i in order:
            cents = found[i].get(li, 0)
            if cents <= 0:
                continue
            if rules[i].stackable:
                stack.append((rules[i].id, cents))
            elif best is None or cents > best[1]:
                best = (rules[i].id, cents)
        chosen = stack
        if best is not None and best[1] > sum(c for _, c in stack):
            chosen = [best]
        excess = sum(c for _, c in chosen) - line.gross
        capped = []
        for rid, cents in reversed(chosen):
            if excess > 0:
                cut = min(cents, excess)
                cents -= cut
                excess -= cut
            capped.append((rid, cents))
        adjustments = [Adjustment(rid, c) for rid, c in reversed(capped) if c > 0]
        results.append(LineResult(line, adjustments))
    applied = {a.rule_id for r in results for a in r.adjustments}
    used = sorted({r.code.upper() for r in rules
                   if getattr(r, "code", None) is not None and r.id in applied})
    return Receipt(results, codes_used=used)
