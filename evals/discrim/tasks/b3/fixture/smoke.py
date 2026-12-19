import sys

from minisearch import Index, search

idx = Index()
idx.add("d1", "fresh apple pie")
idx.add("d2", "apple crumble")
idx.remove("d1")
got = search(idx, "apple")
if got != ["d2"]:
    print("FAIL: removed document still returned: search('apple') -> %r" % (got,))
    sys.exit(1)
print("ok")
