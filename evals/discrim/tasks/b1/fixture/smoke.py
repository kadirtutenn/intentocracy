import sys

from stockbook import Ledger

ledger = Ledger()
ledger.receive("WIDGET", 1, "4.35")
value = ledger.valuation("WIDGET")
if value != 435:
    print("FAIL: 1 unit received at 4.35 is valued at %r cents, expected 435" % value)
    sys.exit(1)
print("ok")
