"""OS-level write confinement (macOS sandbox-exec) for runtimes that cannot enforce a mandate themselves.

Writes are denied everywhere except the mandate's workdir (write mandates only), the runtime's own state
directories, per-user temp/caches and a few device nodes. Network stays available: the runtime must
reach its model provider. Paths are resolved first — /tmp is a symlink and SBPL matches real paths."""
import os
import shutil
from pathlib import Path

HOME = Path.home()
STATE_DIRS = {
    "opencode": [".local/share/opencode", ".local/state/opencode", ".cache/opencode", ".config/opencode"],
    "agy": [".gemini", ".antigravity", "Library/Application Support/Antigravity", ".cache"],
}


def available() -> bool:
    return shutil.which("sandbox-exec") is not None


def _q(p) -> str:
    return '"' + str(p).replace("\\", "\\\\").replace('"', '\\"') + '"'


# toolchain caches a check may fill (uv, npm, swiftpm/Xcode, cargo, go, gradle/maven); not dotfiles, keys or LaunchAgents
CHECK_WRITABLE = ["Library/Caches", ".cache", "Library/Developer", ".npm", ".swiftpm", ".cargo", ".rustup", "go",
                  ".gradle", ".m2", ".local/share/uv", ".bun", ".pnpm-store", ".yarn"]


def profile(runtime: str, workdir: Path | None, write: bool) -> str:
    allow = [os.path.realpath(HOME / d) for d in STATE_DIRS.get(runtime, [])]
    allow += ["/private/var/folders", os.path.realpath(HOME / "Library/Caches")]
    if write and workdir is not None:
        allow.append(os.path.realpath(workdir))
    return _profile(allow)


def check_argv(argv: list[str], workdir: Path, tmp: str) -> list[str]:
    """Host verification runs code the worker wrote (tests, conftest, build scripts): writes are confined to the
    worktree, the check's temp dir and toolchain caches. INTENTOCRACY_SANDBOX_CHECKS=0 revokes it."""
    if os.environ.get("INTENTOCRACY_SANDBOX_CHECKS", "1") == "0" or not available():
        return argv
    allow = [os.path.realpath(HOME / d) for d in CHECK_WRITABLE]
    allow += ["/private/var/folders", os.path.realpath(tmp), os.path.realpath(workdir)]
    return ["sandbox-exec", "-p", _profile(allow), *argv]


def _profile(allow: list[str]) -> str:
    return "\n".join([
        "(version 1)",
        "(allow default)",
        '(deny file-write* (subpath "/"))',  # default-deny: a project outside $HOME is no loophole
        "(allow file-write* " + " ".join(f"(subpath {_q(p)})" for p in allow)
        + ' (literal "/dev/null") (literal "/dev/tty") (literal "/dev/dtracehelper") (regex #"^/dev/fd/"))',
    ])


def wrap(cmd: list[str], runtime: str, workdir: Path, write: bool) -> list[str]:
    return ["sandbox-exec", "-p", profile(runtime, workdir, write), *cmd]
