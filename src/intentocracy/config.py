import os
from dataclasses import dataclass
from pathlib import Path
from typing import Mapping

REPO_ROOT = Path(__file__).resolve().parents[2]


@dataclass(frozen=True)
class Settings:
    home: Path
    host: str
    port: int
    ollaya_url: str
    ollaya_model: str
    embed_backend: str
    embed_url: str
    embed_model: str
    embed_timeout: float
    run_timeout_s: int
    spec_dir: Path

    @property
    def db_path(self) -> Path:
        return self.home / "intentocracy.db"

    @property
    def worktrees(self) -> Path:
        return self.home / "worktrees"

    @property
    def artifacts(self) -> Path:
        return self.home / "artifacts"


def load_settings(env: Mapping[str, str] = os.environ) -> Settings:
    g = env.get
    return Settings(
        home=Path(g("INTENTOCRACY_HOME", "~/.intentocracy")).expanduser(),
        host=g("INTENTOCRACY_HOST", "127.0.0.1"),
        port=int(g("INTENTOCRACY_PORT", "7341")),
        ollaya_url=g("OLLAYA_BASE_URL", "http://127.0.0.1:11435"),
        ollaya_model=g("OLLAYA_MODEL", "laya"),
        embed_backend=g("INTENTOCRACY_EMBEDDING_BACKEND", "ollama"),
        embed_url=g("INTENTOCRACY_EMBEDDING_BASE_URL", "http://127.0.0.1:11434"),
        embed_model=g("INTENTOCRACY_EMBEDDING_MODEL", "nomic-embed-text"),
        embed_timeout=float(g("INTENTOCRACY_EMBEDDING_TIMEOUT_SECONDS", "30")),
        run_timeout_s=int(g("INTENTOCRACY_RUN_TIMEOUT_SECONDS", "900")),
        spec_dir=Path(g("INTENTOCRACY_SPEC_DIR", str(REPO_ROOT / "Intentocracy_base_schema"))),
    )
