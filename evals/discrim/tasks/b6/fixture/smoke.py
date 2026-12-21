import sys

from layered import load

cfg = load(
    {"db": {"host": "localhost"}},
    layers=[{"db": {"port": 5432}}],
    environ={"APPDATA": "C:\\Users\\me\\AppData", "APP__DB__HOST": "db.internal", "PATH": "/bin"},
)
want = {"db": {"host": "db.internal", "port": 5432}}
if cfg != want:
    print("FAIL: unrelated environment variables leaked into the config: %r" % (cfg,))
    sys.exit(1)
print("ok")
