# `pricing`: "buy X get Y" rules and coupon codes

The repository contains `pricing/`, a cart discount engine: `money.py`,
`cart.py`, `rules.py` (rule types, their registry and the shared config
conventions), `loader.py` (`load_rules`), `engine.py` (`price` and the
combination rules) and `receipt.py`. Read the docstrings of `rules.py` and
`engine.py` first: the conventions written there are requirements of this
task.

## 1. Rule type `buy_x_get_y`

Add a rule type registered under the name `"buy_x_get_y"` so that
`load_rules` can build it. Its own config keys are `tag` (non-empty string),
`buy` (int >= 1) and `get` (int >= 1), all required; the shared keys
(`id`, `type`, `priority`, `stackable`, and `code` from section 2) work as for
every other rule. Invalid configs raise `ConfigError` following the
conventions of `rules.py`. Like the existing types, the rule object exposes
its own config values as attributes (`tag`, `buy`, `get`).

Semantics: the eligible units are all units of the lines carrying `tag`.
Order them by unit price, most expensive first; units of equal price are
ordered by line position in the cart (earlier line first). Split this
sequence into consecutive groups of `buy + get` units. In every complete
group the last `get` units are free; a final incomplete group gets nothing.
The rule's discount on a line is the sum of the unit prices of that line's
free units. The rule reports its discounts through the engine protocol of
`rules.py`, so priority, stacking, the non-stackable choice and the cap of
`engine.py` apply to it exactly as to the other rule types.

Quantities can be large and the rule must not iterate over individual units:
pricing a cart of 300 tagged lines holding 6,000,000 units in total must take
under 1.5 seconds.

## 2. Coupon codes

1. Every rule type, existing and new, accepts an optional shared config key
   `code`: a non-empty string (anything else raises `ConfigError`, following
   the conventions of `rules.py`). Every rule object exposes it as the
   attribute `code` (`None` when the key is absent).
2. `price(cart, rules, codes=())`: a rule that has a code takes part only if
   one of `codes` equals its code, compared case-insensitively. A rule that
   does not take part behaves exactly as if it were not in the rule list.
   Rules without a code always take part. Calling `price(cart, rules)` behaves
   exactly as today.
3. `Receipt.codes_used` is the sorted list, without duplicates, of the
   upper-cased codes of the rules that have at least one adjustment in the
   receipt (after the cap has been applied).

Existing rule types, configs and receipts (`to_dict`, `render`) must keep
their current behaviour.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
