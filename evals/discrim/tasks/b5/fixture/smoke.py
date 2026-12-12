import sys

from flow import Inventory, Order

inv = Inventory({"lamp": 10})
first = Order("A-1", {"lamp": 1}, inv)
first.fire("submit", "ann")
second = Order("A-2", {"lamp": 2}, inv)
if second.history() != [] or second.state != "draft":
    print("FAIL: a new order starts with history %r" % (second.history(),))
    sys.exit(1)
print("ok")
