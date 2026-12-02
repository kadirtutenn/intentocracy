"""macOS LaunchAgent for the control plane (loopback only)."""
import os
import plistlib
import subprocess
import sys
from pathlib import Path

LABEL = "com.intentocracy.daemon"
PLIST = Path("~/Library/LaunchAgents").expanduser() / f"{LABEL}.plist"


def plist(home: Path) -> dict:
    logs = home / "logs"
    return {
        "Label": LABEL,
        "ProgramArguments": [sys.executable, "-m", "intentocracy.cli", "daemon", "run"],
        "RunAtLoad": True,
        "KeepAlive": {"SuccessfulExit": False},
        "ThrottleInterval": 10,
        "WorkingDirectory": str(home),
        # launchd starts with a minimal PATH; agent CLIs live in Homebrew and ~/.local/bin
        "EnvironmentVariables": {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "INTENTOCRACY_HOME": str(home),
                                 **{k: v for k, v in os.environ.items() if k in ("INTENTOCRACY_OPENCODE_MODELS", "INTENTOCRACY_OPENCODE_PROVIDERS")}},
        "StandardOutPath": str(logs / "daemon.out.log"),
        "StandardErrorPath": str(logs / "daemon.err.log"),
    }


def install(home: Path) -> str:
    (home / "logs").mkdir(parents=True, exist_ok=True)
    PLIST.parent.mkdir(parents=True, exist_ok=True)
    PLIST.write_bytes(plistlib.dumps(plist(home)))
    domain = f"gui/{os.getuid()}"
    subprocess.run(["launchctl", "bootout", f"{domain}/{LABEL}"], capture_output=True)
    out = subprocess.run(["launchctl", "bootstrap", domain, str(PLIST)], capture_output=True, text=True)
    return out.stderr.strip() or f"installed {PLIST}"


def uninstall() -> str:
    subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{LABEL}"], capture_output=True)
    if PLIST.exists():
        PLIST.unlink()
    return f"removed {LABEL}"
