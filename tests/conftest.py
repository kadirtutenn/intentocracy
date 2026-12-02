import pytest

from intentocracy import db
from intentocracy.config import load_settings


@pytest.fixture(autouse=True)
def _isolated_home(tmp_path, monkeypatch):
    monkeypatch.setenv("INTENTOCRACY_HOME", str(tmp_path / "home"))  # never read the real ~/.intentocracy priors
    monkeypatch.setenv("INTENTOCRACY_VAULT", str(tmp_path / "no-vault"))   # nor the operator's real vault
    # host load is not a test input: a busy machine (agents, browsers) deferred daemon jobs past test timeouts.
    # Tests of backpressure itself set `plane.backpressure` on the instance.
    from intentocracy import breakers
    monkeypatch.setattr(breakers, "backpressure", lambda: None)


@pytest.fixture
def settings(tmp_path, monkeypatch):
    monkeypatch.setenv("INTENTOCRACY_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("INTENTOCRACY_EMBEDDING_BACKEND", "none")  # unit tests never reach a real embedder
    return load_settings()


@pytest.fixture
def conn(settings):
    c = db.connect(settings.db_path)
    yield c
    c.close()
