import sys

from memo import LRUStore

store = LRUStore(maxsize=2)
store.set("a", 1)
store.set("b", 2)
store.get("a")
store.set("c", 3)
if store.get("a") != 1 or store.get("b") is not None:
    print("FAIL: reading 'a' did not protect it from eviction; keys now %r" % (store.keys(),))
    sys.exit(1)
print("ok")
