"""Workspace isolation by mutation risk: read-only work may use the project; everything else gets a worktree."""
import os
import subprocess
import threading
from pathlib import Path


_WT = threading.Lock()   # ponytail: one worktree add/remove at a time process-wide (git ref/lock contention); per-repo locks if it ever shows


class WorkspaceError(Exception):
    pass


_POINTERS: dict[str, str] = {}   # worktree -> its `.git` file exactly as git wrote it


def _git(*args, cwd=None) -> subprocess.CompletedProcess:
    """Every host git call inside a worktree goes through here. The worker can write that worktree, including its `.git`
    pointer file: redirected to a gitdir it made (core.fsmonitor, filter drivers), the host's own unsandboxed git would
    run its code. A pointer that differs from the one git wrote is refused (fail closed)."""
    if cwd is not None and (want := _POINTERS.get(os.path.realpath(cwd))) is not None:
        try:
            have = (Path(cwd) / ".git").read_text()
        except OSError:
            have = None
        if have != want:
            raise WorkspaceError(f"{cwd}/.git was changed inside the worktree; refusing to run git there")
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, timeout=60)


def prepare(project: dict, run_id: str, *, write: bool, isolation: str, root: Path, branch: bool = True,
            base: str = "HEAD") -> Path:
    """`branch=False` gives a detached worktree: work happens but can never be applied (shadow/replay)."""
    if isolation == "native" and not write and base == "HEAD":
        return Path(project["path"])
    if not project.get("is_git") or not project.get("git_sha"):
        raise WorkspaceError("isolated execution needs a git repository with at least one commit")
    dest = Path(root) / run_id
    dest.parent.mkdir(parents=True, exist_ok=True)
    args = ["-b", f"intentocracy/{run_id}"] if (write and branch) else ["--detach"]
    with _WT:
        out = _git("-C", project["path"], "worktree", "add", *args, str(dest), base)
    if out.returncode != 0:
        raise WorkspaceError(out.stderr.strip())
    _POINTERS[os.path.realpath(dest)] = (dest / ".git").read_text()
    return dest


GENERATED = ["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".DS_Store", "node_modules", ".venv",
             ".build", "DerivedData"]
EXCLUDE = [f":(exclude,glob)**/{g}/**" for g in GENERATED] + [f":(exclude,glob)**/{g}" for g in GENERATED] \
    + [":(exclude,glob)**/*.pyc"]


def _generated(path: str) -> bool:
    parts = path.strip('"').split("/")
    return any(p in GENERATED for p in parts) or path.endswith(".pyc")


def changes(workdir: Path) -> list[str]:
    """Paths the agent changed (staged, unstaged, untracked), ignoring caches and build products."""
    out = _git("status", "--porcelain", "--untracked-files=all", cwd=workdir)
    if out.returncode != 0:
        return []
    return [p for p in (line[3:] for line in out.stdout.splitlines()) if not _generated(p)]


def commit_all(workdir: Path, message: str) -> str | None:
    if not changes(workdir):
        return None
    _git("add", "-A", "--", ".", *EXCLUDE, cwd=workdir)
    out = _git("-c", "user.name=Intentocracy", "-c", "user.email=intentocracy@localhost",
               "commit", "-qm", message, cwd=workdir)
    return _git("rev-parse", "HEAD", cwd=workdir).stdout.strip() if out.returncode == 0 else None


def release(project: dict, workdir: Path) -> None:
    """Remove a worktree directory; branches (the evidence) are kept."""
    if Path(workdir) != Path(project["path"]):
        with _WT:
            _git("-C", project["path"], "worktree", "remove", "--force", str(workdir))
        _POINTERS.pop(os.path.realpath(workdir), None)


def has_commit(project_path: str, sha: str) -> bool:
    return _git("-C", project_path, "cat-file", "-e", f"{sha}^{{commit}}").returncode == 0
