import sys
from datetime import datetime

from cronlite import Scheduler

s = Scheduler()
s.add("backup", "15m", datetime(2026, 1, 5, 10, 0))
got = s.due(datetime(2026, 1, 5, 10, 0))
if got != ["backup"]:
    print("FAIL: job starting at 10:00 is not due at 10:00, due() returned %r" % (got,))
    sys.exit(1)
print("ok")
