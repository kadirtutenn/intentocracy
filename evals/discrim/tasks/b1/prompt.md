# Bug report: `stockbook` gives wrong stock numbers

The repository contains `stockbook`, a small stock ledger (stdlib only). It records receipts and sales per SKU, costs sales first-in-first-out (FIFO), and prints a stock report. All money inside the package is an integer number of cents; prices come in as strings such as `"4.35"`.

Public API (import from `stockbook`): `Ledger` (methods `receive(sku, qty, price)`, `sell(sku, qty, price)`, `on_hand(sku)`, `valuation(sku=None)`, `margin(sku)`, `skus()`, `events()`), `InsufficientStock`, `PriceError`, `parse_price(text)`, `format_cents(cents)`, `split_evenly(cents, parts)`, `stock_report(ledger)`, `load_lines(ledger, text)`.

## What users see

1. Receiving 1 unit at `"4.35"` values the stock at 434 cents instead of 435. Other prices such as `"0.29"` and `"19.99"` are also a cent short.
2. When a ledger holds several SKUs, `on_hand`, `valuation(sku)` and `valuation()` of one SKU include units of other SKUs. A brand-new `Ledger()` created after another ledger has been used sometimes already reports stock. Every ledger and every SKU must have its own stock.
3. `events()` is wrong after sales. It returns the history as `(kind, sku, qty, unit_cents)` tuples, oldest first, where `kind` is `"receive"` or `"sell"`. A receive event must always report the quantity and unit price that were received, even after some or all of those units have been sold. Today the quantity shown for old receipts shrinks as stock is sold.
4. Negative amounts print wrongly. A margin of -50 cents shows as `-1.50` in `stock_report`. `format_cents` must render a negative amount as a minus sign followed by the formatting of its absolute value: `format_cents(-50) == "-0.50"`, `format_cents(-123456) == "-1,234.56"`.

## Behaviour that must be preserved

- `parse_price` accepts non-negative prices with at most two decimals and ignores surrounding whitespace: `"12"` is 1200, `"12.5"` is 1250, `" 3.10 "` is 310. It raises `PriceError` (a `ValueError`) for an empty string, a leading sign (`"-1"`, `"+1"`), more than two decimals (`"1.234"`) and non-numeric text (`"abc"`).
- Sales are costed FIFO: `sell` returns the cost of goods sold in cents, consuming the oldest lots first. `margin(sku)` is total sales revenue minus total cost of goods sold for that SKU.
- Selling more units than are on hand raises `InsufficientStock` and leaves the ledger unchanged (`on_hand`, `valuation` and `events()` are exactly as before the call).
- `format_cents` of non-negative amounts is unchanged: `0 -> "0.00"`, `5 -> "0.05"`, `123456 -> "1,234.56"`.
- `stock_report` keeps its layout: a header line, one line per SKU sorted by SKU, then a `TOTAL` line.
- `load_lines` keeps working (it applies `receive,SKU,QTY,PRICE` / `sell,SKU,QTY,PRICE` lines, skips blank and `#` lines, and returns the number of operations applied).
- `split_evenly` is unchanged.

Do not rename public functions, methods or parameters, and do not change their order. Fix the root causes; the package must stay stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
