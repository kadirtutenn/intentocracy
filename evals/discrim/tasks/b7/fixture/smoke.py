import sys

from throttle import ManualClock, make_limiter

clock = ManualClock()
limiter = make_limiter("2/s", kind="window", clock=clock)
limiter.allow("alice")
limiter.allow("alice")
if not limiter.allow("bob"):
    print("FAIL: bob is throttled because alice used her quota")
    sys.exit(1)
print("ok")
